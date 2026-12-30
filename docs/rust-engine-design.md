# StaticDB in Rust: design

This is the long version, with the reasons and the plans. For how it works today, begin with
[Architecture](./architecture.md), and for how to use it with [API](./api.md).

Status: steps 1 to 8 are done. That is a complete database for one machine, for Rust, Python and the command line. Some of
its tests were put off, see [Still to test](#still-to-test). It was made simpler on the way, see
[Collections and partition keys](#collections-and-partition-keys) and
[Simpler commands and API](#simpler-commands-and-api). The HTTP server and several machines are only
proposed. Written 2026-12-26, last changed 2026-12-29.

## Goal

Rewrite StaticDB in Rust as a distributed key-value store that uses all SSDs of a machine and grows by
adding machines to a cluster. Programs save structs and get structs back. Photos and other files are blocks of
bytes, stored exactly as sent. Most data will come in and go out over HTTP. It still works on one machine as a
library, from a shell and from Python.

Six promises:

- **Safe commits.** A commit is saved completely or not at all. After a crash, no confirmed commit is
  missing.
- **No fixed size.** Data is split into partitions, which can later move to new machines.
- **Streaming.** Values are read and written in small pieces, so a value never has to
  fit in memory.
- **Bounded space.** Each SSD gets a size limit that is never passed. Freed space is
  reused before any more is taken.
- **Contained failures.** A dead SSD affects only the partitions on it. Once
  replication exists, they are rebuilt from copies on other machines.
- **Correct before available.** If something is missing or in doubt, the answer is an error, never
  a wrong, old or incomplete value.

Not in the first version:

- Opening database files made by the C++ version.
- Looking inside values. Programs that store JSON read and check it themselves.
- Reading a whole collection in sorted order.
- Encryption of stored data.
- Several programs opening the same folders at once. They will share a database
  through the server instead.

## Terms

| Term | Meaning |
|---|---|
| Machine | One running StaticDB process with one or more SSDs |
| Store | One data folder on one SSD, with its own engine and WAL. For StaticDB, a RAID of several SSDs is one SSD |
| Collection | A named set of objects, like a table. Every object is in exactly one |
| Partition key | The part of an address that decides on which SSD an object is |
| Partition | All objects whose partition keys have hashes with the same first 16 bits. There are 65,536. Each is in one store as a whole |
| Shard | Some partitions that stay together. This only matters with several machines |
| Copy | The same shard held by another machine, for safety |
| WAL | Write-ahead log: every change is written here first |
| Page file | One file per store that holds all of its data |
| Slot | A 64 KiB piece of the page file. It is either free or belongs to one owner |
| Block | 4 KiB, a sixteenth of a slot. The smallest piece that is read and checked |
| Object | A key with its value |
| Sorted table | Keys and values in order, stored in slots, never changed once written |
| Large value | A value over 256 KiB, stored in its own slots |
| Memory table | The newest changes, sorted in memory. When it is full, it is saved as a sorted table |
| Manifest | The list of a store's sorted tables, partitions and slots in use |

## Overview

```
Machine
├── Store 1 on SSD 1: engine + WAL → its partitions
├── Store 2 on SSD 2: engine + WAL → its partitions
└── Store 3 on SSD 3: engine + WAL → its partitions
```

| Decision | Reason | Cost |
|---|---|---|
| Values are plain bytes | Any data can be stored, and nothing has to be parsed or checked | The database cannot return part of a value by name, or notice bad JSON |
| Whole partitions on one SSD | SSDs work in parallel, and one failure stays contained | One partition is never faster than one SSD |
| One engine and WAL per SSD, shared by its partitions | One flush can save commits to many partitions | Moving a partition to another machine will mean copying a range of keys, not a folder |
| Nothing moves between the SSDs of a machine | Much less code, and far less that can go wrong. RAID protects against a dead SSD | An SSD cannot be added later, and one that is full stays full until something is deleted |
| LSM engine: WAL, then memory, then sorted tables | Keys do not have to fit in memory, and writes are sequential | Data is rewritten in the background, and a read may check several tables |
| All data in one page file of 64 KiB slots | Any free slot fits any data, so space is always reusable and one size limit covers everything | We track free slots ourselves, and a mistake there would corrupt data |
| 4 KiB blocks | A small object costs one 4 KiB read. With 16 or more reads at once, the test machine did about twice as many per second as with 16 KiB blocks, for slightly less CPU per read | Slightly more space than 16 KiB blocks, about 0.5%, and later compression would save less |
| Large values in their own slots | They can be streamed, and compaction does not rewrite them | Up to one slot is partly empty per value |
| Partitions are ranges of the partition key's hash | Partition keys spread evenly, and what is in a partition is together in every table | Listing keys has to ask every SSD |
| A commit has one partition key | It is always on one SSD, takes one flush there, and is never half saved | Changing two partition keys takes two commits |
| Tokio for waiting, ordinary threads for disk work | Thousands of requests can wait without a thread each, and a slow SSD does not hold up the others | A read from disk has to pass between threads |

CockroachDB also gives each store its own LSM engine and never puts two copies of
the same data on one machine
([storage layer](https://www.cockroachlabs.com/docs/stable/architecture/storage-layer)).

## Collections and partition keys

Decided on 2026-12-27 and built by now, see [Order of work](#order-of-work). The goal was the simplest logic that is still safe,
with little CPU and memory.

**The model.** Every object is in a collection, which is like a table. There is no global one. An
object has an address of three parts:

| Part | Example | What it does |
|---|---|---|
| Collection | `orders` | Says which table the object is in. It has to be created first |
| Partition key | `user1` | Decides on which SSD the object is |
| Key | `order-17` | Tells the objects of one partition key apart |

- A collection is created with or without a partition key, and that never changes. Without one, the
  key itself decides on which SSD the object is.
- Reading needs the partition key too. A key is only unique within its partition key.
- Everything under one partition key has to fit on one SSD. A user ID works well, a country does not.
- The same partition key means the same SSD, in all collections. In a collection without one, the key
  counts as its own partition key.

**One commit, one partition key.** A commit can change many objects in many collections, but all of
them have the same partition key. It is therefore always on one SSD and takes one flush there. All or
nothing across SSDs was given up for this. A program that changes two partition keys makes two
commits, and after a crash it can find only the first one.

### Layers

| Layer | Its job | Does not know |
|---|---|---|
| API | Turns structs into bytes and back | Where anything is |
| Store | Finds out which disk has a key, from its partition key. Has the list of collections | Files, WAL, tables, slots |
| Disk, one per SSD | Saves and finds the bytes of a key, and survives crashes. Everything on its SSD is its own business | Structs, collections, partition keys, other disks |

These names differ from the rest of this document: what is called "store" there is a disk here. The
crates have the new names already, but in the code, the type for one disk is still called `Store`.

The disk deals only in bytes. It is given a key, and it answers with the value or with "there is none":

```rust
disk.save(changes).await?;                               // all or nothing, safe when it returns
let value = disk.get(key).await?;                        // the bytes, or None
let stream = disk.get_stream(key).await?;                // the same, piece by piece
let large = disk.upload(key, input).await?;              // written now, saved with `save`
```

Which bytes belong to a key, in which slots they are and how the WAL is used cannot be seen from
outside.

**Inside the disk** are three parts:

| Part | What it is |
|---|---|
| Memory | The newest changes, and a cache of other objects, for all collections. It serves the reads, see [Memory](#memory) |
| Log | Adds to the end of a file. The WAL and the manifest use it. Each save is there completely or not at all |
| Pages | `pages.dat`, the real store of all objects |

**Pages** is built. Only it handles `pages.dat`. It takes any number of bytes and gives back a place,
reads any part of what is at a place, and frees a place. Slots and blocks are known only there:

```rust
let mut writing = pages.start();
pages.reserve(&mut writing, Room::AtLeast(size_now))?;   // or Room::For(size), if it is known
file.write(&mut writing, &part)?;                          // again and again, while it arrives
let written = writing.finish();
let place = written.after(&pages.flush()?);                // one flush can be for many places

file.read_into(&place, from, count, &mut bytes)?;          // any part of it
place.info();                                              // what the manifest saves
let place = pages.claim(&info);                            // found again after opening
drop(place);                                               // its room is free again
```

- **A place exists only after a flush.** `finish` gives something that nothing can refer to yet, and
  only the proof of a flush turns it into a `Place`. The compiler makes sure of that.
- **Nobody can write past the room they have,** or into a place that is finished.
- **Each thread has a `PageFile` of its own,** with the only buffer that reading and writing takes.
- **Data is checked in pieces of 4,080 bytes.** This number is the only thing about blocks that can be
  seen from outside, because a table is faster if its own parts end where a piece ends.

The rest of the disk packs small objects into tables, and saves the places in the manifest without
looking into them. The disk does not keep a list of every object, because that would take about 24
bytes of memory for each, or 24 GB for a billion. The index of a table says which 4 KiB to read
instead.

| Crate | What is in it |
|---|---|
| `staticdb` | The API, later with structs |
| `staticdb-store` | Finds the disk for each key |
| `staticdb-disk` | Everything on one SSD |
| `staticdb-files` | Log and Pages. The disk uses it, and the store for its few files, such as `STORE` |
| `staticdb-bitmap` | The map of free slots. Finds, takes and frees numbers, and knows nothing about files. Only Pages uses it |
| `staticdb-types` | Keys, objects and errors |

All of them exist.

The WAL and the manifest stay modules of the disk. Only the disk uses them, and they describe its own
tables.

### Which disk

This takes two steps, and each has a trait of its own, so that other strategies can be added:

```rust
/// Which partition a partition key is in. It has to give the same answer for ever.
trait Partitioner {
    fn partition(&self, partition_key: &[u8]) -> Partition;
}

/// Which disk gets a partition. It is only asked when a database is made.
trait Placement {
    /// Gives a place in this list, which has the number and the limit of each disk.
    fn place(&self, partition: Partition, stores: &[(u32, u64)]) -> usize;
}
```

| Trait | First version | Possible later |
|---|---|---|
| `Partitioner` | Hash: the first 16 bits of SipHash with the database's secret | Ranges of keys |
| `Placement` | By room: each disk gets its share of all limits. All partitions of a disk are next to each other, so there is little to write down | Round robin, rendezvous hashing |

**The partition** is a number from 0 to 65,535. It has to be calculated the same way for ever, because
otherwise a key could not be found again. The strategy is therefore chosen when the database is
created, and its name is saved in the `STORE` file. A database with a name that this version does not
know is not opened. The number of partitions can be raised later by splitting each one into equal
parts.

**The disk** of each partition is decided once, when the database is made, and never changes. The `STORE`
file of every SSD says who has what. In memory, that is a table with 4 bytes for each partition, 256 KB in
all. Reads and commits only look there and never ask the strategy. So any strategy is safe, also round
robin. A test does that.

Finding the disk costs one hash and one lookup. A database with a single folder needs no hash for that.

### Nothing moves between SSDs

Decided on 2026-12-28. **All SSDs are used, and what is once on an SSD stays there.** The hash spreads the
partition keys evenly, and each SSD gets as many partitions as fit its share of all size limits. So all of
them fill up at about the same time.

Moving partitions was built and tested before that, and then removed. It was the largest and most
difficult part of the store and of the disk. What it was good for is done in other ways:

| What for | How now |
|---|---|
| An SSD dies | RAID in the machine, and later copies on other machines |
| More space | Another machine. Partitions will move between machines, once that is built |
| One SSD is fuller than the others | That is rare, because the hash spreads the keys. It takes a partition key with very much data |

**The price:**

- **An SSD cannot be added to a database later.** Whoever wants that has to make the volume under the
  folder larger and raise its limit, or make a new database and copy everything.
- **Everything under one partition key has to fit on one SSD,** next to what else is there. If that SSD is
  full, it refuses new values, although others may have room.
- **How the data is divided depends on the limits at the start.** Changing one later moves nothing.

The code that moved partitions is in the history of the repository, up to pull request 11. Moving between
machines needs other steps, because there the copies have to agree.

### Full, dead and missing SSDs

**Full.** Each disk frees the space of replaced and deleted objects by merging. Objects that are still in
use are never deleted to make room. If a disk is full, a write to it gives an error. All other disks go on
as usual.

**Dead.** StaticDB keeps no second copy on another SSD of the same machine. RAID does that, below the
folder. Without it, the data of a dead SSD is lost until there are copies on other machines.

**Missing at the start.** The database does not open and names the SSD, as today. So a loose cable is
noticed at once. A program can ask to open without that SSD:

- Everything in the partitions on it gives the error `Unavailable`, never "not found", because the data
  may still be there. All other partitions work as usual.
- Until it is back, no collection is created or deleted.
- A collection that is only on some of the lists that are there can be used all the same. The missing
  SSD may not know it yet. That is safe, because nobody else can get its number or its name before
  that SSD is back and has been told.

### Memory

Memory is the only cache for objects, and the SSD is the only real store. Next to the objects, only
the indexes and filters of the tables are in memory, which say where to look on the SSD.

**A read never gives anything that is not safely on the SSD yet.** A save therefore has a fixed order:

1. The commit is written to the WAL and flushed. If that fails, nobody ever sees it.
2. Its objects are put in memory, all at the same moment. From here on, reads find them.
3. The caller gets the answer.
4. A thread in the background writes the objects from memory to `pages.dat` and flushes it. After
   that is in the manifest, the WAL file is deleted. The WAL is only read again after a crash.

Each disk has two parts in memory, for all collections:

| Part | What is in it | How long it stays |
|---|---|---|
| Memory tables | What is not in `pages.dat` yet, deletes included, sorted | It has to stay, because otherwise only the WAL would have it. Once a table takes 128 MiB, it is written. If the next 128 MiB are full before that is done, commits wait |
| Cache | Objects that are in `pages.dat` already | They can go at any time, and do once the cache has reached its limit |

- A read looks in the memory tables first, then in the cache, and then in the sorted tables. What it
  finds there is put in the cache. An object that is in memory needs no disk thread and is not copied.
- **What is used stays.** Each object in the cache has a mark, which a read sets. When there is no more
  room, a hand goes round over all objects. It removes those without the mark, and takes the mark off
  the others. New objects start without it, so writing or reading many objects once does not push out
  those that are read often. This needs no list in the exact order of use, which every read would have
  to change.
- After a memory table is written, its objects go to the cache, and keys that it deleted leave it. The
  values are not copied for that.
- **An old object must not get back into memory.** While a slow read is on its way, a newer version can be
  saved, written to `pages.dat` and dropped from memory again. So each disk has a counter. A read notes
  it before it looks where the data is, and what it finds only gets into the cache if the counter is
  still the same. Whoever writes a memory table raises the counter first, then changes the cache, and
  only then drops the memory table.
- Merging does not change what a key has, so it does not matter to the cache.
- Values over 256 KiB are not kept in memory, only where they are. They are streamed from the SSD. Keys
  that do not exist are not remembered.
- The cache is split into up to 64 parts with a lock each, so that reads rarely wait for each other.
- **The limit is a setting for each disk,** `cache_memory`, 256 MiB by default. It covers keys, values and
  about 170 bytes more for each object. With 0, there is no cache. The memory tables come on top.

On the test machine, with 5 million objects of 100 bytes and 256 callers:

| Limit | Objects in the cache | Written per second | Read at random | 9 of 10 reads from the same 1% |
|---|---|---|---|---|
| 0 | None | 940,000 | 290,000 | 280,000 |
| 256 MiB | 900,000 | 910,000 | 370,000 | 4,600,000 |
| 1 GiB | 3,600,000 | 890,000 | 5,400,000 | 6,600,000 |

Without the cache, nearly all of these reads come from the cache of the operating system. That one saves
reading from the SSD, but the block still has to be fetched by a disk thread, checked and searched each
time. Each number was measured once, and they differ by about 5% from run to run.

### Two saves at the same time

If two programs read an object, change it and save it, the second save would replace the first one
without anyone noticing. So a save can say which version of the object it is based on:

```rust
orders.update(("user1", 17), |order| order.price = 60).await?;   // does all of this by itself

if let Some((mut order, version)) = orders.get_with_version(("user1", 17)).await? {
    // ... change the order, which can take long ...
    orders.replace(&order, version).await?;   // error `Changed` if somebody saved it since
}
```

A [transaction](#library-api) has both of them too. Between the store and a disk, it looks like this:

```rust
let found = disk.get_with_version(key).await?;       // the bytes and their version
let mut checks = Checks::new();
checks.add(key, Some(version))?;                     // or `None`: there must be no object
let looked = disk.look_up(&checks).await?;           // which versions there are now
let result = disk.send(changes, looked, place);      // checked again when it is its turn
```

- After `Changed`, the program reads the object again, makes its change again, and saves it again. `update` does
  that until it works. In a transaction, the program has to do all of it again.
- **If the answer never arrives,** for example after a timeout, the save may still have worked. Trying it
  again then gives `Changed` because of the program's own save. So it has to look first whether its
  change is there already, or it makes it twice.
- **The version is the number of the commit** that saved the object last. Tables and the cache have it
  for every object already, so this takes no more room.
- A disk can also check that an object does not exist yet. That is `insert`, and the error is `Exists`. A deleted
  object counts as one that does not exist.
- A commit can check several objects of its partition key. If one check fails, nothing is saved. The
  checks of one commit can take 1 MiB, which is enough for 17,000 keys of 20 bytes.
- The disk checks right before it writes the commit to the WAL, in the order of the commits. A commit
  also sees the ones that are flushed together with it. If that flush fails, all of them fail. A commit
  whose check fails takes no commit number, because a gap in the WAL's numbers looks like damage.
- **The check itself never waits for the SSD,** because all other commits would wait with it. It takes
  two steps:
  1. Before the commit gets into the queue, its versions are looked up. The last commit that could be
     seen at that moment is noted.
  2. When it is its turn, the writer looks for a newer change to these keys: in the same group, and in
     the memory tables. If there is none, what was looked up is still true, unless a commit from after the
     lookup is in a sorted table by now. Then nobody can tell, and the versions are looked up again, without
     the program noticing. That is rare, because a whole memory table has to be saved in between.
- **`Changed` comes only when the newer version can be read.** Otherwise the program would read the old
  one again, and fail again.
- A plain `put` checks nothing. It is for programs that do not read the object first.
- Over HTTP, this is what `ETag` and `If-Match` are for.

On the test machine, a check costs less than the numbers differ from run to run. These are commits per
second with one object of 100 bytes, each measured three times without a cache:

| Callers | Without checks | One check, object in memory | One check, object on the SSD |
|---|---|---|---|
| 1 | 400 to 490 | 330 to 430 | 420 to 430 |
| 256 | 47,000 to 53,000 | 48,000 to 52,000 | 47,000 to 51,000 |
| 4,096 | 172,000 to 178,000 | 166,000 to 176,000 | 168,000 to 186,000 |

The operating system still had most of the objects "on the SSD" in its own cache. If 256 callers all
change the same object, only one of them is saved with each flush, which is about 380 per second.

### What a disk saves

Its files are the WAL, the manifest, and `pages.dat` with its sorted tables and slots. Objects are
sorted by hash. With the first `Partitioner`, the partition is the first 16 bits of that hash, so the
data of each partition is next to each other in every table already. That will help when partitions move
between machines.

The store puts the three parts of an address into one key:

| Field | Size |
|---|---|
| Length of the next field | 2 |
| Partition key, or the key itself if the collection has no partition key | |
| Number of the collection | 4 |
| Key, if there is a partition key | |

For the disk, that is just bytes. It only knows that the first field is hashed, and sorts by that
hash. Because the hash can be calculated again, it is not saved. Collections have numbers so that
their names are not repeated in every key.

**No two addresses give the same key,** because each part can be read back: the length says where the
first field ends, the number always has 4 bytes, and the key is what is left. If nothing is left, there
is no partition key, because a key is never empty. So `("a", "bc")` and `("ab", "c")` are different
objects, and so is the same address in two collections.

**The disk finds a hash for any bytes,** also for those from a damaged file: if the length is 0 or does
not fit, the whole key is hashed.

### Creating a collection

Every SSD already has a small file, `STORE`, that lists all SSDs of the database. The collections are in
the same list. In memory, they are sorted by name, so finding one never needs an SSD.

```rust
let orders = store.create_collection("orders", &kind).await?;    // objects or files, and its keys
```

A new collection is added to the list, the list gets the next version number, and the whole file is
written to one SSD after the other, with a flush on each.

- **It can be used once it is on every SSD.** So whichever SSD is lost or left out later, the others know
  its number.
- **When the database opens,** the list with the highest version is right, and all others are replaced by it.
- **A newer list has everything that an older one has.** If writing it to some SSD fails, the collection
  stays in the list although nobody can use it yet, and the next list has it too. Otherwise it could be
  lost: the database is opened without one SSD, the collection is there and gets orders, and then the SSD
  comes back with a newer list that does not have it.
- **No number is used twice.** The next one is in the list.
- **One at a time,** on a thread of its own. If the caller stops waiting, it is finished all the same, and
  closing the database waits for it.
- **It is not possible** while an SSD is missing, or while a disk has stopped after a failed flush.

| What happens | Answer | After that |
|---|---|---|
| Writing to an SSD or a flush fails | `ResultUnknown` | It can be tried again at once, and has the same number then. Creating another one finishes this one too |
| Power cut or crash | None | If it is on one SSD, the next opening finishes it. If not, it does not exist |

Creating the same one again always gives the same number. If anything about it is different, the names or types of its
keys or what it holds, it is an error.

**Why the whole file.** A file that only grows would write less, but it needs its own rules for entries that
are cut off or only on some SSDs. That was built first and took more than twice as much code. Collections are
like tables: there are few, and they are rarely created. So there can be at most 10,000. Whoever wants one
for each user should use a partition key instead.

On the test machine, with one SSD:

| What | Time |
|---|---|
| Creating a collection, with one folder | 3 ms |
| The same with 10,000 collections, which were 280 KB before keys had names and types | 5 ms |
| With two folders | 5 ms |
| Opening a database with 10,000 collections and nothing else | 18 ms |

Since then, a new list is flushed once more after it got its name, which takes 1 to 3 ms for each folder.

Addresses make reads from memory a little slower than before there were collections, because a key is put
together and hashed for each one: 1.73 instead of 1.85 million per second with one caller, and about 6
instead of 7 million with 256. Commits and reads that need the SSD are as fast as before.

### Deleting a collection

A deleted collection is gone at once, and its space is freed later:

```rust
let was_there = db.delete_collection("orders").await?;   // takes as long for ten million objects as for ten
```

1. New commits to the collection wait. All that came before are in the queues of their disks by then. A
   commit never holds anything while it waits, so deleting does not have to wait for a program that is slow
   or has stopped in the middle of a commit.
2. "Closing" is written into the list on every SSD, with a flush.
3. The collection is taken off the list, and the list is written to every SSD again. Then the call returns.
   From here on, there is no such collection, for reads and for writes.
4. In the background, each disk [clears out](#clearing-out-what-is-not-needed) the objects.

**Nobody has to remember what was deleted.** Numbers of collections go up and are never used again. So a
number that is not in the list, but lower than the next one, is that of a deleted collection. That is the
rule by which the disks clear out. A new collection called `orders` gets a new number and starts empty,
even while the old objects are still being removed.

| What happens | Answer | After that |
|---|---|---|
| "Closing" cannot be written everywhere | `NotSaved` | The collection is in use as before |
| The list without it cannot be written everywhere | `ResultUnknown` | Nobody can use it any more. Deleting it again finishes it, and so does the next change of the list or the next opening |
| Power cut or crash | None | If one SSD has the list without it, it is deleted. If not, it is in use as before |

**Why it is written twice.** Say one SSD got the list without the collection before a power cut, and the
database is then opened without that SSD. If the others knew nothing, they would accept new orders, and those
would be gone when that SSD is back with its newer list. With "closing", they know. The collection can then be
read but not changed until all SSDs are there.

- **The disk still does not know collections.** The store gives it a function that says for a key
  whether its object is still needed.
- Streams that are being read at that moment can finish.
- This is not possible while an SSD is missing, because its list could not be changed.
- It cannot be undone. The space is not free right away, and until then it counts as used.

A failed or interrupted try can leave "closing" in the list. With all SSDs, that means nothing. If one is
missing later, the collection can only be read until all of them are back.

On the test machine, deleting takes 12 ms with one folder and 21 ms with two on the same SSD, with one
million objects as with none. Their 130 to 150 MB were free about 0.3 s later.

### Clearing out what is not needed

The disk is told what is still needed, and does the rest by itself:

```rust
/// Says for the bytes of a key whether its object is still needed.
type IsNeeded = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

disk.clear_out(number, is_needed);     // starts it, and does not wait for it

let opening = Opening::read(..)?.clearing(number, is_needed);   // the same when a disk is opened
```

The number goes up each time that the answers change, and means the same on all disks. The number and
the function are always kept together, so nobody can mix the answers of two numbers.

**What the store promises** for each key that is not needed any more:

- It is never needed again, no commit that is sent after the call changes it, and nobody asks for it.
- The number is safely on an SSD before the call, and every later opening gets the same or a higher one.
  A disk that has cleared out more than it is told when it opens does not open.

**How the objects go:**

| Where | What happens |
|---|---|
| Large values | Free as soon as somebody has read their key in a table, and the manifest says so. A download that is still running keeps its value until it ends |
| Memory tables | If something in memory can be unneeded, the memory table is saved early, once for each number. Saving leaves out what is not needed |
| Merging | Leaves it out in every level, deletes too |
| All other tables | Each is read once for each number, one at a time. After each, the disk rests as long as it has read, unless there is something to merge. If a tenth of the bytes or more is not needed, the table is written again in its place |
| Cache | Nothing is done. Nobody asks for these objects, so they go when there is no more room |

So deleting ten objects does not write the whole SSD again. What is left in a table goes when the table
is merged anyway, or with `compact`.

**What the disk knows about each table.** It has two marks in the manifest: up to which number it has
nothing unneeded, and up to which number it was read. The first one is raised only if the function of
that number was asked for all keys of the table, and in the same change of the manifest that makes it
true. Memory tables have a mark too: the number at which they were started, because no commit from after that
can have anything unneeded. What is read back from the WAL is asked for when the disk opens.

Nobody has to wait for the end of it, because the numbers of deleted collections are never used again. Only
the tests ask whether something can be left.

- **If the function panics,** the objects stay, and the table keeps its first mark. It is tried again with
  the next number and after the next opening. All other tables are cleared.
- **If there is no room** to write a table again, the others come first. They can make some.
- **After a restart,** only tables that were not read for this number yet are read.
- **If there is always something to merge,** one step in eight still reads a table.

On the test machine, with 8 million objects of 100 bytes, which take 1 GB:

| What | Time |
|---|---|
| Reading everything. A twentieth is not needed, so nothing is written again | 2.2 to 2.4 s, half of it at rest |
| Half is not needed, so everything is written again | 4.9 s, and 0.51 GB are free |
| The other half is not needed either | 1.1 s, and nothing is left |

| 128 callers that commit and 128 that read | Commits per second | Reads per second |
|---|---|---|
| Alone | 39,000 to 42,000 | 359,000 to 390,000 |
| While everything is read again and again | 39,000 to 42,000 | 347,000 to 370,000 |

As long as nothing was ever cleared out, there is no function that could be asked. Saving 8 million
objects and merging them then took 12.2 seconds on average, and 12.0 before this was built, each measured
ten times. With a function, it was about 4% more in three runs. The same measurement differs by up to 13%
from run to run.

### Buffers for streams

Each upload or download of a large value has two buffers: one is filled while the other one is written
or sent, then they swap. The buffers come from one pool for the whole database:

```rust
let [part, spare] = buffers.take_pair().await;   // waits if fewer than two are free
// ... fill, write, swap ...
drop([part, spare]);                             // back into the pool, for the next stream
```

- **The pool is the limit.** However many streams there are, their buffers never take more memory than
  the pool may have. The next ones wait in the order in which they came.
- **Both buffers are taken at once.** If each stream took one and then waited for its second, all of
  them could wait for each other for ever. There is always room for at least two.
- **Buffers are made when they are first needed,** with their full size, and then used again until the
  database is closed. None ever grows. The old bytes are not wiped, so each buffer knows how many of
  its bytes are new, and gives out only those.
- **A buffer goes back by itself** when it is dropped. If a request is cancelled while a disk thread
  still works with a buffer, it goes back when that thread is done.
- **Small values** hardly need the pool. A download reads them as a whole, as `get` does. An upload
  whose size is given only takes as much memory as that. If it is not given, nobody can tell that the
  value is small, so the upload waits for two buffers.
- **Settings:** `stream_memory` is how much memory the pool may have, 256 MiB by default, and
  `stream_buffer` is how large a buffer is, 255 KiB by default. A buffer always holds whole pieces of
  4,080 bytes, so that blocks are never split. It is at least as large as the largest small value,
  because an upload only knows that a value is small if it ends before the first buffer is full.
  Settings that do not fit are rounded or limited.
- **Checksums** need one more buffer while a piece is written. Each disk thread keeps one of its own.
- **A flush every 64 MiB** during an upload, so that the operating system never holds much that is not
  on the SSD yet. The upload goes on writing meanwhile, but waits for that flush before it starts the
  next one. So at most about 128 MiB of an upload are not flushed. If a flush fails, so does the
  upload, and the store accepts nothing more until it is opened again.
- **Copies.** If a large value was uploaded for one address and is saved under another one, it can be on the
  wrong SSD. The commit then copies it, with one buffer from the pool. At that point, it holds nothing that
  a stream waits for.
- **Slow clients** keep their buffers as long as they are connected. The HTTP server has to end streams
  that stand still, or a few hundred of them could make all others wait.
- **Passing a download on to an upload** takes four buffers. If all buffers belong to tasks that do
  this and have only two yet, they wait for each other for ever. The server must not do this without
  a limit of its own.

Everywhere in the code, a `Vec` is made with its capacity if the size is known or can be estimated.

### Structs

A program saves a struct and gets a struct back:

```rust
#[derive(Serialize, Deserialize, Record)]
struct Order {
    #[partition_key]
    user: String,
    #[id]
    order_id: u64,
    price: u32,
}

let orders = db.collection::<Order>("orders").await?;          // the struct says which keys there are
orders.insert(&order).await?;
let order: Option<Order> = orders.get(("user1", 17)).await?;   // the compiler checks the address
```

- **Only the crate `staticdb` knows structs.** It turns them into MessagePack with the names of the fields, and
  the store gets bytes. Other languages can read that. The names cost some bytes in every object.
- **Where a struct is** follows from its own fields: `#[id]` once, and `#[partition_key]` if it needs one. A small
  macro writes that down for each struct, in the crate `staticdb-derive`.
- **Types of keys.** A `String` is text, `Vec<u8>` and `[u8; N]` are bytes, and `i8` to `i64` and `u8` to `u64` are
  numbers. With a wrong type, or without the partition key, a program does not compile. A number over
  2^63 - 1 or an empty key is an error when it runs.
- **The collection knows its keys,** with the names of the fields and their types. A struct with other keys cannot
  open it. So the macro refuses a key that serde would save under another name, or not always.
- **A struct can change later.** Fields that it does not have any more are ignored. New ones need a default.
  If a field has another type now, reading an older object gives the error `Struct`, which says what does
  not fit. The keys have to stay the same fields. `update` and `put` save only the fields that the struct has, so
  others are gone.
- **Files are plain bytes.** Photos and other large things go to `Files`, which are streamed. Structs cannot be
  opened as files, and files not as structs.
- **There are no data types any more.** What a photo is, the program knows, or it saves that in a struct
  next to it.

### Python package

The package `staticdb` saves objects of dataclasses, which need no marks. What its functions look like is in
[New functions in Python](#new-functions-in-python).

- **Rust and Python read the same objects.** Both save MessagePack with the names of the fields, and a test in
  each of them has the same fixed bytes. One thing differs: Python saves `bytes` as real bytes, and Rust saves a
  `Vec<u8>` or `[u8; N]` as a list of numbers. Rust reads both. Python does too, but only for the fields of the object
  itself: if an object does not fit, it makes bytes of these lists and tries again. Deeper inside, Rust needs
  `serde_bytes`. Both can open the same collection if the names and types of its keys and what it holds are the same.
- **What could not be read is not saved.** Python does not check the types of fields. So everything that saves an
  object reads its bytes once before that, and gives a `StructError` if they do not fit the dataclass.
- **Keys are checked right away,** also for a list. Their type has to be exactly the one of the collection, so
  `True` is not the number 1. A wrong name or type is a `TypeError`.
- **`update` keeps what it does not know.** It takes the object apart into the bytes of its fields and replaces only
  those in `set`. So the fields of a newer program stay as they are, byte by byte.
- **Two halves.** Python turns objects into bytes, with the library `msgspec`, and checks names and types. The other half
  is in Rust, uses `staticdb-store` directly, and gets only keys, bytes and open files.
- **Every change is a transaction.** `orders.put(order)` is one with a single change, so there is only one way to
  save something.
- **Functions simply wait.** Other threads of Python go on meanwhile, and Ctrl+C works. There is no `async`
  version. No runtime is needed: the caller itself runs the future, and sleeps until a thread of the
  store wakes it.
- **Errors are exceptions,** with the names of the Rust ones, like `ChangedError`. If a file that is uploaded
  cannot be read, the program gets its own exception back.
- **A process that was forked** cannot use a database that was opened before, because the threads are missing.

### What goes away

- **Gone.** Commits over several SSDs, ranges of any size, and key groups with `{braces}`. The partition
  key does the same in the open.
- **Gone.** Everything that moved data between SSDs: joint commits with the crate `staticdb-joint`, the mover,
  adding and emptying an SSD, and the answer that a key is elsewhere.
- **Gone.** Data types. There are structs and files instead.

Each step that changes the files gives them a new format version, and older stores cannot be opened.

### Order of work

From the bottom up. Nothing is built on a layer before that layer is complete and tested on its own.

**The lowest layer**

1. **Done.** The crates have their new names, and `staticdb` is split into the API and the store. Files
   only moved.
2. **Done.** The map of free slots has a crate of its own, Pages gives out places, and the log has
   crash tests of its own. Files have format version 3.

**The disk**

3. **Done.** Keys are bytes instead of text.
4. **Done.** The memory as a cache with a size limit, instead of only the newest objects.
5. **Done.** The pool of buffers for streams, and a flush every 64 MiB during an upload.
6. **Done.** Checking versions, inside a disk. Programs got it with step 11.
7. **Done.** What a disk has to do when a collection is deleted: clear out what is not needed, asking for
   each key. Files have format version 5. Moving partitions was built here too, and is gone again.

**The store and the API**

8. **Done.** Collections and addresses of three parts, the table of partitions instead of ranges, and one
   partition key for each commit. Files have format version 6.
9. **Done.** [Nothing moves between SSDs](#nothing-moves-between-ssds) any more, and everything that was
   only there for that is removed. Files have format version 7.
10. **Done.** Deleting a collection. Files have format version 8.
11. **Done.** Structs, and saving only if an object has not changed. Files have format version 9.

Each step ends with all tests passing.

Queries come later. A query over a whole collection can then ask all SSDs at the same time.

### Still open

A review on 2026-12-27 left these to be decided:

- **Very large partition keys.** 50 GB of small objects under one partition key need an index of about 1 GB,
  because it has a whole key for each block. And they can fill one SSD while others have room.
- **A program that stops in the middle of creating or deleting a collection,** without giving it up, can keep
  all others from doing the same, and closing the database too. It takes one that no longer runs its own
  future but does not drop it either.
- **One limit for all memory.** The limits are for each disk today. `get` also reads a large value whole,
  the queue of commits is limited by number and not by size, and each large value takes about 150
  bytes of memory.

## Simpler commands and API

Decided on 2026-12-29, and all of it is built by now: names and types of keys, numbers, and [lists](#listing) in the
[disk and the store](#who-does-what), the functions for Rust and Python, and the commands. The first command line and API
worked, but were confusing: keys had to be written twice, nobody could see which value was what, and nothing could be listed.
The sections [Structs](#structs), [Python package](#python-package), [Library API](#library-api) and
[Command line](#command-line) say the rest.

**Every command is one sentence:** what to do, on which collection, which one, and what changes.

```
update orders where user = user1, order_id = 17 set price = 60
```

- **A collection is only a name,** like `orders`. It knows which fields are its partition key and its ID.
- **Every value has its name,** the partition key and the ID too. So nothing depends on the order.
- **The same words** in the shell, in Python and in Rust: `insert`, `get`, `update` and `delete`.

Two other styles were dropped: paths like `orders/user1/order-17`, because nobody could tell what the parts are, and real
SQL, because it promises searches and joins that would read everything.

### Commands

| Command | Effect |
|---|---|
| `create orders with partition key = user, id = order_id number` | Makes a collection |
| `create users with id = name` | The same without a partition key |
| `create photos for files with partition key = user, id = name` | Makes a collection for files |
| `insert orders user = user1, order_id = 17, price = 50` | Adds an object. If there is one already, that is an error |
| `get orders where user = user1, order_id = 17` | Shows one object |
| `get orders where user = user1` | Shows all of this partition key, sorted by ID |
| `get orders` | Shows everything. It reads the whole database |
| `update orders where user = user1, order_id = 17 set price = 60` | Changes these fields and leaves the others |
| `delete orders where user = user1, order_id = 16` | Deletes one object |
| `insert photos user = user1, name = beach.jpg from C:/beach.jpg` | Copies a file into the database |
| `get photos where user = user1, name = beach.jpg to C:/copy.jpg` | Copies it out. It never replaces a file |
| `begin`, `commit`, `rollback` | Several changes, all or nothing |
| `drop orders forever` | Deletes a collection. Without the last word, it only says what would happen |
| `show collections` | All collections, with their partition key and ID |
| `show status` | How full each folder is |
| `compact`, `help`, `quit` | As before |

**How a sentence is read**

- `where` and `set` can come in any order. Between two values is a comma or the word `and`. A `;` at the end does no harm.
- Quotes are needed around spaces, commas and `=`: `name = "Anna B"`. Single and double quotes are the same. A quote inside
  is written twice. Names can be in quotes too. A quote in the middle of a word is just a letter, as in `O'Brien`, and so is
  a `\`.
- After `=` always comes a value, and what is before it is always a name. So a field can also be called `where` or `from`.
- `50` is a number, `true` and `false` are what they are, `null` is nothing, `[1, 2]` and `{"city": "Dublin"}` are JSON, and
  everything else is text. In quotes, it is always text: `zip = "01234"`. What begins with `[` or `{` has to be JSON.
- A whole number over 64 bits would lose digits, so it is refused. In quotes, it is text.
- For the partition key and the ID, the collection knows the type. If it is text, `user = 5` is the text 5. In `create`, the
  type comes after the name: `number`, `bytes` or `text`, which can be left out. Bytes are written like `0x0aff`.
- Only `=` works after `where`, and only with the partition key and the ID. `where price = 50` is refused.

**What it refuses, and what it says**

| Sentence | Answer |
|---|---|
| `get order where user = user1` | There is no collection order. Did you mean orders? |
| `get orders where order_id = 17` | Say which user too: where user = ..., order_id = ... |
| `get orders where price = 50` | orders can only be searched by user and order_id, not by price. |
| `insert orders user = user1, order_id = 17, price = 5` | There is one already with user = user1, order_id = 17. To change it, use update. |
| `update orders where user = user1, order_id = 17 set price = cheap` | price is a number, so cheap does not fit. |
| `update orders ... set order_id = 5` | order_id cannot change, because it says which one it is. |
| `delete orders where user = user1` | Say which one: where user = ..., order_id = ... |

An `update` compares with the value that the field has now. It can add a field, and change one that is `null`. Each field can
become `null`. A fraction stays one, so `price = 3` is saved as 3.0 if it was 2.5. Bytes cannot be changed. All fields that are
not in the sentence stay as they are, byte by byte.

**In the shell,** several objects are shown as a table and a single one as a list of its fields. After 100 rows, Enter shows
more, and any other word stops. The columns of each table are the fields of its own rows, so a long list does not have to
be in memory. Values over 40 characters are cut there, but not if a single object is shown. Between `begin` and `commit`, `get`
shows what is saved, without the changes that wait. A file is shown with its size.

**If there is nothing,** `get` only says so: `Nothing found.` But `update`, `delete` and copying a file out fail then, because
they did not do what they should.

**Several changes** need the same partition key, and each object can be changed only once. `create`, `drop` and `compact` have
to wait until `commit` or `rollback`. A file is copied right away, but nobody can see it before the `commit`. If the
sentences end without a `commit`, nothing is saved, and the program says so.

**From the command line of the computer,** the whole sentence goes in double quotes, because PowerShell takes the commas out
otherwise. Inside of it, single quotes work everywhere: `"get users where name = 'Anna B'"`.

```
staticdb my-data new
staticdb my-data "get orders where user = user1, order_id = 17"
staticdb my-data --json "get orders where user = user1"       # one object in each line
staticdb my-data < commands.txt                                 # ends at the first problem
```

**With `--json`,** everything that would be a table or an object is JSON, and complete. JSON has no bytes, so they are text like
`"0x0aff"`, and so is a number that is none, like `"NaN"`. If there is nothing, nothing is written.

**What turned out differently**

- `size` cannot be the name of a key of files, because `get` shows the size of each file under this name. Python does not
  allow it either.
- In JSON, `show status` has bytes instead of GiB, and a collection without a partition key has `null` there instead of `-`.

### New functions in Python

```python
@dataclass
class Order:                    # a normal class, nothing is marked
    user: str
    order_id: int
    price: int

with staticdb.open("my-data") as db:
    orders = db.collection("orders", Order, partition_key="user", id="order_id")

    orders.insert(Order(user="user1", order_id=17, price=50))
    order = orders.get(user="user1", order_id=17)             # None if there is none
    for order in orders.list(user="user1"):                   # without user: everything
        ...
    orders.update(user="user1", order_id=17, set={"price": 60})
    was_there = orders.delete(user="user1", order_id=16)

    if found := orders.get_with_version(user="user1", order_id=17):
        order, version = found
        order.price += 1
        orders.replace(order, version)                        # ChangedError if somebody was faster

    photos = db.files("photos", partition_key="user", id="name")
    photos.insert(file, user="user1", name="beach.jpg")       # bytes or an open file
    data = photos.get(user="user1", name="beach.jpg")         # or get_stream
    for photo in photos.list(user="user1"):                   # {"user": ..., "name": ..., "size": ...}
        ...

    with db.transaction() as t:                               # saved at the end, or not at all after an error
        t.delete(orders, user="user1", order_id=16)
        t.insert(orders, order)
```

- **`collection` finds a collection or makes it.** If it is there already, the two names can be left out. If they are given
  and are other ones, that is an error right away, which says what the keys really are. Before, a program with the wrong
  fields only found nothing.
- **The types of the keys** come from the class: `str`, `int` or `bytes`. `files` has text, or another type with
  `id=("photo_id", int)`.
- **Two names cannot be keys:** `set`, and `size` for files. They have another meaning in `update`, `insert` and `list`.
- **`put(order)`** saves an object whether it is there or not. It is only for programs.
- **`get_with_version` and `replace`** stay for changes that depend on the old value, like adding 1.
- **A list goes on after an error.** An object that does not fit the class gives a `StructError` once, and the next call
  gives the next object. A list never ends early without an error.
- **A transaction works only inside of its `with` block.** After that, using it is an error, also for a thread that is too
  late. Each object can be changed only once in it.
- **An open file is written to the disk right away,** also in a transaction. Before that, the transaction looks
  if the file fits in it, and `insert` if there is one already. So nobody waits for a large file that cannot be saved
  anyway.
- **New errors:** `ExistsError` from `insert`, and `NotFoundError` from `update`.
- `Key`, `PartitionKey`, `Address`, `Changes`, `Upload`, `create_collection`, `create_files` and `delete_collection` are
  gone. The last one is `db.drop("orders")` now.

### New functions in Rust

```rust
#[derive(Serialize, Deserialize, Record)]
struct Order {
    #[partition_key]
    user: String,
    #[id]
    order_id: u64,
    price: u32,
}

let orders = db.collection::<Order>("orders").await?;
orders.insert(&order).await?;
let order = orders.get(("user1", 17)).await?;
let mut all = orders.list("user1")?;
while let Some(order) = all.next().await? { /* ... */ }      // list_all()? for everything
orders.update(("user1", 17), |order| order.price = 60).await?;
let was_there = orders.delete(("user1", 16)).await?;

let photos = db.files("photos", ("user", "name")).await?;    // ("photo_id", KeyType::Number) if it is not text
photos.insert(("user1", "beach.jpg"), file, size).await?;    // anything that can be read, and its size if it is known
let photo = photos.get_stream(("user1", "beach.jpg")).await?;

let mut t = db.transaction();
t.insert(&orders, &order)?;
t.delete(&orders, ("user1", 16))?;
t.insert_file(&photos, ("user1", "cat.jpg"), file, size).await?;
t.commit().await?;

db.drop_collection("orders").await?;                         // only `drop` has another meaning in Rust
```

Rust has no arguments with names. So the struct marks its keys, the partition key comes first, and the compiler checks their
types. The function in `update` can run more than once. The macro refuses a key that is saved under another name.

### How the commands work inside

Most of it is there already. The new functions use the [versions](#two-saves-at-the-same-time) of objects:

| Function | What happens |
|---|---|
| `insert` | A commit with the check that there is no such object. The disk can do that already |
| `update` | Reads the object with its version, changes the fields, and saves it only if it still has this version. If somebody else was faster, it does all that again |
| `delete` | The same way, so it can say whether there was one |
| `put` | Checks nothing |

- **Two people change the same order at once.** One changes the price and the other the address. Both changes are kept, because
  the slower one starts again with the newer order.
- **In a transaction,** `insert` checks at the end, and `update` reads right away. If something was changed meanwhile, nothing is
  saved, and the program gets `ChangedError` or `ExistsError` and can do it all again. Everything needs the same partition key,
  and what does not is refused at once.
- **If the answer never arrives,** an `insert` can have worked. Trying it again then says that there is one already.
- **`update` in Python** checks the new object against the class before it is saved, like `put`.

**Numbers as keys.** A partition key or ID can be a whole number between -2^63 and 2^63 - 1. It is saved as 8 bytes, highest byte
first, with the top bit flipped. A larger one is refused. So the order of the bytes is the order of the numbers, and 9 comes before 10. Nothing else
in a [key](#from-a-key-to-its-data) changes. The number 5 and the text `5` are different partition keys.
A key of another type than its collection has is an error, also bytes instead of text. The store knows the types:

```rust
let field = |name: &str, ty| KeyField { name: name.into(), ty };
let kind = Kind {
    holds: Holds::Objects,                                   // or Holds::Files
    partition_key: Some(field("user", KeyType::Text)),       // or None
    id: field("order_id", KeyType::Number),                  // or KeyType::Bytes
};
let orders = store.create_collection("orders", &kind).await?;
let order = orders.get(("user1", 17)).await?;                // bytes, or None
```

### Listing

On an SSD, objects are sorted by the hash of the partition key, then by partition key, collection and ID. So all orders of a
user already lie next to each other in each table, sorted by ID. Listing them reads that part of every table and of the
memory, and merges it like merging tables does.

- **In parts.** Each part has up to 1,000 objects or 256 KiB. It is read by a disk thread and copied, and then nothing is held
  any more. The next part starts after the last ID. So a slow reader keeps no table and no memory busy, and a list of any
  length needs little memory. A part also ends after it went through 8 MiB, because very many deleted objects can lie between
  two others. So a part can be empty although there is more. In a test with a million tiny deletes, none took over 30 ms.
- **What a list promises.** Everything that is there all the time comes exactly once. What is saved or deleted meanwhile can be
  in it or not, always with a value that it had during the list. It is not a picture of one moment, so a transaction can be in
  it by half.
- **Never incomplete without saying so.** A damaged table, an object that does not fit the class, a closed database or a
  dropped collection ends the list with an error. If a folder is missing, the list of a whole collection fails before it
  begins. A key on the disk that does not fit the types of its collection is damage, and so is one that no collection can have.
- **When it was dropped or closed,** what is left of the part in memory still comes, because it was right when it was read. The
  next part gives the error. A dropped collection is looked for after each part was read, because its objects may be cleared out
  by then.
- **After an error,** the next call tries the same place again. So a list can go on if a disk failed only once.
- **Text is sorted by its bytes,** so `order-10` comes before `order-9`.
- **Files** are listed with their size, without reading them. Objects over 256 KiB are read one by one, each when it is its
  turn. If one was deleted by then, it is left out.
- **The cache** is not used. It does not know which objects are missing in it, so a list would have to look into the tables
  anyway. It is not filled either, so a long list does not push out what is read often.
- **Damage** ends the list, but a list does not mark the table as damaged. Only merging does that. A step of merging that was
  chosen just before would otherwise put the table into a level where it hides other objects.
- **A whole collection** has no such place, because the partition keys of all collections are mixed. So `get orders` reads
  everything on every SSD, one after the other, and leaves out what belongs to others. With 1 TB, that takes many
  minutes. It is fine for small databases, for the shell and for copying everything, and nothing that a program should
  do for each request.

The layer of the disk has one new function. It still knows only bytes:

```rust
Listing::Prefix(bytes)               // everything that begins with these bytes, which have the whole partition key
Listing::Only(function)              // everything on the disk for which this function gives true

let part = disk.list(&listing, after).await?;
part.objects                         // keys with their values, or with the size of large ones
part.next                            // the next part comes after this key, or there is none
```

On the test machine, with a million objects of 100 bytes, 100 for each partition key. All files were in the memory of Windows:

| What | All merged | With 10 new tables |
|---|---|---|
| Lists of one partition key per second, one caller | 25,000 | 7,400 |
| The same with 16 callers | 145,000 | 22,000 |
| The first list after opening | 0.9 ms | 1.9 ms |
| Going through everything for one object of 100 | 1,500 MB/s | 550 MB/s |

A list reads 16 KiB of each table at first, and twice as much each time that it needs more, up to 256 KiB. With 256 KiB from the
start, short lists were two to six times slower.

The store puts the lists of the disks together. It knows which disk has a partition key, and goes through all of them for a whole
collection:

```rust
let mut list = orders.list(Some("user1".into()))?;           // or None for everything
while let Some(order) = list.next().await? {
    // order.partition_key, order.id, order.size, and order.value, which files do not have
}
```

Between two parts, a list keeps neither the database nor its folders open. With the same million objects, all merged, one
caller gets up to 21,000 lists of a partition key per second through the store, and 16 callers get 145,000. The disk alone gave
up to 24,700 and 157,000 at the same time. Listing the whole collection took 0.3 s. Reading single objects is as fast as it was
before keys had types.

### Who does what

| Crate | New |
|---|---|
| `staticdb-disk` | `list`. Done |
| `staticdb-store` | Collections with the names and types of their keys, numbers in keys, lists over all disks. Done |
| `staticdb`, `staticdb-derive` | The new functions, and `#[id]`. Done |
| `staticdb-python` | Arguments with names, normal classes. Done |
| `staticdb-cli` | Reads the sentences, shows tables. Done |

**The files.** Only the list of collections in [`STORE`](#store-file) changes. For each collection, it has the number, whether it holds
objects or files, whether it is being deleted, and for its one or two keys the name and the type: text, number or bytes. Files have
format version 10, and databases made before cannot be opened. Rust, Python and the command line can open the same collections.

**The HTTP server** can use the same names later: `GET /orders?user=user1&order_id=17`.

### Steps for this

From the bottom up, each with its own tests and pull request:

12. **Listing in a disk.** Done. A list agrees with a simple model, while others save, tables are merged and the disk fails.
13. **The store.** Done. Names and types of keys, numbers, and lists over all disks. Files have format version 10. The tests with
    random databases use collections of all kinds, and compare their lists with a simple model.
14. **Rust and Python.** Done. The new functions. Many threads insert, update and delete the same objects, and no change gets lost.
15. **The command line.** Done. The sentences and tables, and the new README. Every sentence in this section is a test, the ones
    that are refused included.

### Left out for now

- Searching other fields, and `<` or `>`.
- Changing a field inside of another one, and removing a field.
- Changing or deleting several objects with one sentence.
- How many objects a collection has. Nobody counts them.
- A faster list of a whole collection. For that, objects would have to be sorted by collection first, which changes much inside
  the disk.

## Partitions

**Which partition an object is in.** Its partition key is hashed to a 64-bit number, and the first 16 bits
of it are the partition. So there are 65,536, and each is a range of hashes. The hash is SipHash-2-4 with
a random secret made when the database is created, so nobody can craft keys that all land in one
partition. The hash can never change for an existing database.

**What stays together.** All objects with the same partition key, in all collections, because they have
the same hash. A commit can change them together.

**How keys are stored.** Inside the engine, objects are sorted by the 8-byte hash and then by
[the whole key](#what-a-disk-saves). Each partition is then one unbroken range of the engine's data. The
hash is not saved with each object, because it can be calculated again from the key.

**Who has which partition.** A partition is always in one store as a whole. A new database gives each
store as many as fit its share of all size limits, all of them next to each other. That never changes.

With several machines, some partitions together will be a shard, which is copied to other machines as a
whole.

## Several SSDs

The database is opened with a list of folders, one per SSD, each with a size limit, or with a
[config file](./api.md#config-file) that has all of this. Two folders on the same SSD work but gain nothing. What is below a folder does not matter: it can be a RAID
that looks like one large SSD.

```
E:\staticdb\
├── STORE              which database and store this is, who has which partitions, and all collections
├── LOCK               stops a second program from opening the store
├── MANIFEST           which sorted tables it has, and where reading the WAL starts
├── wal\000012.wal     recent changes
└── pages.dat          all data, in 64 KiB slots
```

`STORE` holds the database ID, this store's number, the hash secret, how many stores there are, which
partitions each of them has, the name of the [`Partitioner`](#which-disk) and the collections. If the lists
differ after a crash, the one with the highest version wins.

**Finding the store.** The database makes a [table](#which-disk) of all partitions from that list when it
opens. After that, it never changes. Each store only knows keys and bytes, and not which keys it should
have.

**The folders of a database never change.** [Nothing moves between SSDs](#nothing-moves-between-ssds), so a
new folder would stay empty, and one that is taken away would be missed. A folder that is given in addition
is refused.

**A missing or damaged SSD.** Opening fails and names the store. The caller can choose to open
without it. Then:

- Everything in the missing partitions gives an "unavailable" error, never "not found", and `$keys` fails
  instead of returning a partial list. Everything else can be read and changed.
- No collection can be created or deleted.

An empty folder in place of a missing one changes nothing about that. It never counts as the one that was
there before.

**Until there are copies on other machines, a dead SSD means its partitions are lost,** unless there is a
RAID below the folder that keeps copies. The other protection is a backup: close the database and copy all
of its folders together.

## Commits

Changes wait in memory until `commit`. Only the program that makes them has them. If two programs change
the same object, the later commit wins.

**All or nothing.** All changes of a commit have the same partition key, so they are on one SSD. They can
be in several collections. All of them are saved together or not at all, and readers see all of them
from the same moment on.

**A commit is one entry in the WAL.** One flush saves it, together with all others that are waiting.

**Order.** The commits of one store become visible in the order of its WAL.

## Streaming

The engine does all of this for one store. The HTTP parts come with the server.

**Uploads are streamed in, but saved only at the end.** A client can disconnect halfway,
so nothing is visible until the last byte has arrived. Until then, readers see the old value.

1. The address, login and declared size are checked before the body is read. The partition key gives the
   partition, and so the SSD. If the size is known and the value is large, its slots are reserved now, so
   an upload that cannot fit is refused at once.
2. The body is read in small pieces through a [stream reader](#stream-readers). If the size is
   known, it has to match.
3. If it has less than 255 KiB, it is saved as a normal commit.
4. If it is larger, it is written to free slots as it arrives. An upload of unknown size
   takes 16 slots (1 MiB) at a time. The page file is flushed after every 64 MiB and at the end. Then a
   WAL entry listing the slots makes the value live.
5. The client is answered after the WAL flush.

If the upload fails, its slots go back to being free and the key keeps its old value. After
a crash this happens by itself, because the slots were never recorded as used. If two
uploads to one key overlap, the one that finishes last wins.

A body is never streamed straight into the WAL. Everything on an SSD shares one WAL, so
one slow client would hold up every other write.

**Downloads are streamed out.** Each piece is read, its checksum is checked, and then it
is sent. A download shows the value as it was when it started, even if the value is
replaced meanwhile. If something fails partway, the connection is cut, so the client can
tell that the download is incomplete.

**Imports.** One request can carry many records. They are read one at a time and saved in
batches. If the import stops, finished batches stay saved. Running the same import again
is safe unless something else has changed those keys since.

**Slow and many clients.** Each upload or download of a large value has two
[buffers](#buffers-for-streams) of 255 KiB: one on the network side and one on the SSD side. When both
are full, the server stops reading from the client, or from the SSD for a download.

Total memory for these buffers is capped, at 256 MiB unless set otherwise. That is enough for 514
streams at a time. Each one takes both of its buffers before it starts, so one that has started can
always finish. Without that, many half-finished uploads could fill the cap and all wait for each other.

On the test machine, one 1 GiB value was uploaded at about 1.7 GB/s and downloaded at about 2.8 GB/s.
With values of 300 KB and 16 callers, there were about 1,000 uploads and 43,000 downloads per second,
however large the cache was. Without a cache, the whole program never used more than 23 MiB of memory
for all of that, and 280 MiB with 1,000 callers.

All uploads share one page file, and a flush writes what others have written so far too. That is fast
enough: small commits did not get slower while four large uploads were running, and saving a value of
300 KiB took 59 ms instead of 13 ms. This was measured before uploads were flushed in between.

Connections that stop moving are closed, so an old download cannot hold on to replaced
slots forever.

## Slots

All data of a store is in `pages.dat`, which is divided into 64 KiB slots. Sorted tables
and large values both live there:

```
slot:    0         1         2         3         4         5         6
      [header] [report1] [report1] [ table ] [ table ] [report1] [  free  ]

report1 → slots 1-2, 5        table 12 → slots 3-4
```

Slots are stored as ranges, "from 1, take 2", so even a 1 GiB value usually needs only a few
numbers. Small values are packed together inside sorted tables, because a slot each would
waste nearly all of the space.

**Choosing slots.** Free slots always come first:

1. The first run of free slots that is long enough for all of the data. The search ends after 1,000
   runs, or more for very large values. In 4 TiB of scattered slots it would otherwise take up to
   0.2 seconds, and everybody else would wait.
2. If none was found, the first free slots, wherever they are.
3. Only when there are too few free slots does the file grow. It starts with 64 MiB, then
   doubles, and from 1 GiB on it grows by 1 GiB at a time. It stops where the limit leaves just
   enough room for the WAL and manifest.

Taking the lowest slots first keeps the end of the file free. When the last quarter of the file
is completely free, it is cut off and returned to the SSD, at least 64 MiB and at most 1 GiB at
a time. That happens only if as much is still free afterwards, because merging would soon need
it again.

**Never overwrite a slot in use.** New data always goes to free slots, and the metadata
switches to it only after it is flushed. The old slots become free once that switch is
flushed too, and no download, export or move that started earlier is still reading them.

**Freeing large values.** When a commit replaces or deletes a large value, its slots are free as
soon as that commit is saved. For this, the store keeps a list in memory of all keys that have a
large value, with its owner number, size and slots. That takes about 150 bytes per value. Keys are
in this list as 128-bit hashes, which no two keys ever share. So neither a commit nor a download
has to look for a large value's slots on the disk, and compaction never copies or frees them.

A download that is still running keeps the slots of its value until it ends.

**Freeing sorted tables.** Compaction frees the old tables' slots in the same manifest change
that adds the new tables.

**After a failed flush,** nobody knows which slots the disk says are in use. The store then gives
out no more slots until it is opened again.

**Tracking.** One bit per slot is enough, about 4 MB of memory for a 2 TB SSD. 64 of them are looked
at together, so full regions are skipped quickly: finding the last free slots of 4 TiB takes 0.2
milliseconds. The manifest and the WAL together say which slots are used, so the map is rebuilt on
opening. Large values are
counted only after the WAL was read, because a commit there may have freed the slots of a value
that the manifest still lists. If two owners claim one slot, or a slot is outside the file, the
store is damaged and does not open.

## From a key to its data

A key leads to one object. The object holds either the bytes themselves or says which large value
it is:

```
address → partition → store → object → bytes, or large value → slots → bytes
```

| Value | Where its bytes are |
|---|---|
| Small, under about 4 KiB | In a block shared with other objects. About 32 objects of 100 bytes fit in one |
| Medium, up to 256 KiB | Next to the key as well, across several blocks in a row |
| Large, over 256 KiB | In slots of its own, as many as it needs. Next to the key is only its owner number |

As a sketch:

```rust
enum Object {
    Small(Vec<u8>),     // up to 256 KiB
    Large(OwnerId),     // larger
}

struct Place { owner: OwnerId, size: u64, slots: Vec<Run> }
struct Run { first: u32, count: u32 }
```

For example, a 10 MiB video needs 161 slots:

```
"video1" → large value 77, 10,485,760 bytes
large value 77 → slots: from 5 take 100, from 230 take 61
```

- **The list is in order,** so any part can be found by calculation. Byte 8,000,000 of the video
  is in block 1,960, which is block 8 of slot 252.
- **A slot belongs to one large value or one sorted table,** never to two. Small and medium
  objects do not own slots. They live in the slots of their sorted table.
- **Replacing a value makes a new object** with new slots. The old slots are freed as described
  above.
- **A scattered value has a longer list.** Each range takes 8 bytes. In the worst case, a 1 GiB
  value in 16,449 separate slots needs a list of about 130 KB.

## Space limits

Each SSD is given a limit when the database is opened, for example 80 GB of a 100 GB SSD.
Without one, the limit is 80% of the SSD's size. It covers the page file, the WAL and the manifest. The
space is not taken up front. `STORE` does not count. It is small: 10,000 collections take about 300 KB.

| Used, as a share of the limit | What happens |
|---|---|
| Below 80% | Normal |
| 80%, warning | Metrics show a warning |
| 90%, full | New and replaced values are refused. Reads, deletes and compaction still work |
| 100% | Never passed, unless the limit was lowered |

"Used" counts slots in use or reserved, plus the WAL and manifest. Free slots inside the page file
do not count, because they can be reused.

**Why refuse at 90%.** A delete also has to be written down, and compaction writes new tables
before it frees the old ones. Without a reserve, a full store could never be emptied again. The
reserve is at least 1 GiB for compaction, plus 512 MiB and a thousandth of the limit for the WAL
and manifest. A small store is therefore full before 90%: with a limit of 4 GiB, at 2.5 GiB, and
the warning comes at about 2.2 GiB. If even the reserve runs out, the store only accepts reads.

**Making room.** Deleting a large value frees its space at once. Smaller ones are freed by
compaction, which works harder in a full store: it also merges when that would free only 2% of the
data, and saves the memory table early for that. It does the same after an upload was refused.
`compact` frees everything.

**Replacing needs room too.** Data in use is never overwritten, so replacing a 1 GB value needs
1 GB free for a moment. On a full store, delete it first.

**Only the full SSD refuses.** Everything on other SSDs can still be written. The error says which store
is full.

**Other programs** can fill the SSD as well. The store looks at the real free space whenever it has
written a table, and before each upload. It counts as full while less than the reserve is left,
free slots included. Space the file has already grown into is safe: growing a file reserves the
space at once, on Linux with `fallocate`.

**Changing the limit.** It can be raised at any time. If it is lowered below what is
used, the store counts as full until enough is deleted. Until then,
its files may take up to 1 GiB more than what is in use, because not even deletes could be saved
without some room. That gets less as space is freed.

**Metrics**, per store: limit, used and free space, warning and full state, refused writes, large
values, tables that wait to be merged, and how often commits were saved and how long that took.

## Inside a store

**Write.** One writer per store:

1. Collects the commits that are waiting into one group of up to 64 MiB.
2. Checks those that say [which versions](#two-saves-at-the-same-time) they are based on, and gives each
   commit that is saved the store's next commit number.
3. Appends the group to the WAL and flushes once.
4. Puts the changes in the memory table and answers the callers, in order.

The next group is not written until the flush has finished. Recovery relies on this.

**Memory table to sorted table.** A memory table is full when it takes 128 MiB of memory. A new
one and a new WAL file are then started, and the full one is saved like this:

1. It is written to free slots as a sorted table, and the page file is flushed.
2. The manifest records the new table, the last commit number in it, which keys got or lost a large
   value, and that reading the WAL now starts with the next file. That is one change with one flush.
3. Reads switch from the memory table to the sorted table. By then, its objects are in the
   [cache](#memory).
4. The WAL file is deleted.

Each memory table has a WAL file of its own, so a file never holds anything that is still
needed when its table is saved. Commits carry on meanwhile. If the next memory table is full
before the save has finished, commits wait for it. If saving fails, for example because the SSD
is full, nothing is lost: the table stays in memory, commits are refused once there is no more
room, and the next one tries again.

**Read.** Look in the memory tables, then in the [cache](#memory), then in the new sorted tables from
newest to oldest, then in one table of each level. Filters skip most tables that do not hold the key.

Each read uses a snapshot: the tables in use and the store's last visible commit when the read started. Newer changes are ignored, so a read never sees half a commit, and it never waits for a
flush. There is one exception: if a large value is replaced while a read is still looking for
it, the read looks again and gives the newer value. A read holds on to its tables until it ends,
so a sorted table needs only the newest change to each key.

**Memory for finding objects.** With many small objects, this matters more than disk space:

- The index holds about 8 bytes for each block: the hash of the first object that starts there.
  Where neighbouring blocks have the same hash, as with a large partition key, it holds the key too.
- Tables on the deepest level have no filter. That level holds about 90% of all objects, and a
  read that gets that far usually finds its key there. The cost is one disk read for most keys
  that do not exist.
- Indexes and filters stay in memory up to a limit of 512 MiB per store. Beyond that,
  the parts used least are dropped and read from the SSD again when needed.
- Merging puts nothing there, so it does not push out what reads need. A step reads the index of
  each of its tables once and keeps it until the step ends. That is about 2 MB for 800 MB of tables,
  and more only if large partition keys are among them.

In a test, 60 million objects with 20-byte keys and 100-byte values took 127 bytes each on disk.
They were written at about 810,000 objects per second and then replaced in random order at about
590,000, merging included. No commit took longer than 0.13 seconds, and the program never used
more than 360 MB of memory. For 1 billion objects that means about 127 GB on disk, and an
estimated 0.4 GB of memory for indexes and filters. That was before there was a [cache](#memory) for
objects, which comes on top.

**Large values.** A value over 256 KiB is stored in its own slots, and the sorted tables hold
only a pointer to it. At that size at most 20% of the space is wasted in the last slot. The
exact limit is 261,120 bytes, which is what fits in 64 blocks. It is a starting value and not
part of the format. Damage inside a large value is found when it is read, and gives an error for
that key only. Damage in a sorted table gives an error for the keys in that block, or for every
key that is looked up in the table if its index is damaged. Compaction leaves that table alone
instead of dropping its keys. If a block with nothing but filter is damaged, nothing is lost: reads
go on without the filter, and compaction does not need it, so the damage is gone once the table is
merged.

**Compaction** merges sorted tables in the background, so that old values and deleted keys stop
taking up space and reads have fewer tables to look in:

```
memory → new tables      up to 20, any of them can hold any key
         level 3         1% of the data
         level 2         10% of the data
         level 1         everything else, the oldest data
```

- **Levels.** In a level, each key is in one table at most, so a read looks in one table per level.
  The deepest level has no size limit, and each one above it is a tenth of the size of the next.
  A level that would be smaller than 256 MiB is left out. A store therefore has one level up to
  2.5 GiB, two up to 25 GiB and so on. Once merging has caught up, old values take at most about a
  tenth of the space. While the test above replaced values without a break, it was up to a fifth.
- **When.** Once there are 4 new tables, they are merged into the highest level. A level that has
  become too large passes on the table that is worth it most: the one that moves much data and
  needs little rewritten.
- **Deletes** are small but set much space free. Each one counts as much as an average object of
  the deepest level, so deleting medium-sized objects starts merging by itself. A delete is
  forgotten once it reaches the deepest level.
- **Small steps.** A step handles one range of keys and rewrites about 256 MiB of the deeper level.
  What was moved no longer counts in the table it came from: the manifest records from which key on
  the table still counts. Tables of the deeper level without anything new in their range stay as
  they are. All steps together never need more than about 800 MiB of free space, however large the
  store is.
- **Threads.** A step is cut into up to 4 ranges, which are merged at the same time. Then there is
  one flush, and one manifest change makes all of it count.
- **Turns.** Reading a table to [clear it out](#clearing-out-what-is-not-needed) comes last. But it gets
  one step in eight, even if there is always something to merge.
- **Falling behind.** With more than 8 new tables, commits are slowed down, more with each table.
  With 20, saving memory tables waits, and commits wait with it.
- **Failures.** A step that fails changes nothing and is tried again later. A table with a
  damaged block, except one with nothing but filter, is left as it is, and merging goes on around
  it. New tables then go to the level above it. If the damaged table is itself a new one, everything
  newer stays above it, so old values can take up to as much space again.

It runs by itself. The `compact` command forces a full pass, after which no old data from before it
is left, except where a table is damaged. New commits go on meanwhile and do not keep it from
ending.

**Threads.** Waiting is async, and disk work runs on ordinary threads. See
[Tokio and threads](#tokio-and-threads). All disk and clock access goes through a small
interface, so tests can fake failures.

## File formats

Numbers are little-endian. Checksums are CRC-32, which catches accidental damage but not
deliberate edits.

### File header

Every file except `LOCK` starts with these 40 bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | Signature: `89 53 44 42 0D 0A 1A 0A` |
| 8 | 2 | Format version, `10`. Stores with an older one cannot be opened |
| 10 | 1 | File kind: `1` WAL, `2` manifest, `3` page file, `4` store |
| 11 | 1 | Reserved, `0` |
| 12 | 4 | Flags, `0` for now, kept for later features such as encryption |
| 16 | 8 | Number of the WAL file, `0` for the others |
| 24 | 8 | Marker: random for each WAL and manifest, `0` for the others |
| 32 | 4 | Store number |
| 36 | 4 | Checksum of the 36 bytes before it |

A file with an unknown version or flag, or the wrong number for its name or store, is refused.
So is a file of the C++ version, which starts with `staticDB V1.0`: it is not a StaticDB file. New files are written under a temporary name, flushed
and then renamed. After that, the file and its folder are flushed, because a new name is only safe on Windows once
the file was flushed, and on Linux once the folder was.

Owner numbers have 64 bits. Each time a store is opened, they start at a random place, so none is
ever used twice in practice, also after a crash, and nothing has to be saved to make sure of it.

### Store file

After the header, `STORE` holds:

| Offset | Size | Field |
|---|---|---|
| 0 | 16 | Database ID, random |
| 16 | 16 | Hash secret, random |
| 32 | 1 | Length of the next field |
| 33 | | Name of the [`Partitioner`](#which-disk), `hash` for now |
| | 4 | Number of stores. The first one has the number 1 |
| | 4 | Number of the next entries |
| | | Who has which partitions, from the first to the last one: the number of a store (4) and how many partitions it has from there on (4). Together they are 65,536 |
| | 8 | Version of the list of collections. `0` means that the database is still being made |
| | 4 | Number for the next collection. No number is used twice |
| | 4 | Number of collections |
| | | For each collection its number (4), its flags (1), its name, and what is known about its partition key, if it has one, and its ID |
| | 4 | Checksum of everything after the header |

The flags of a collection are `1` if it holds files, `2` while it is being deleted, and `4` if it has a partition key, added
together. Of the partition key and the ID, the file has the type (1) and the name. The type is `0` for text, `1` for a whole number
and `2` for bytes. Each name is its length (1) and its text in UTF-8. Any other flag or type is refused.

Everything before the version is decided when the database is made, and is the same in all folders for ever.

A new store writes `STORE` after its other files. If there is none, but the WAL shows that there were
commits, that is damage.

A new database first makes all of its stores with version `0`, and then writes every
`STORE` again with version `1`. If it is interrupted before any store has version `1`, there was
never a commit, and it starts over.

### WAL

After the header come groups, one after another:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | The marker from this file's header |
| 8 | 4 | Checksum of the rest of the group |
| 12 | 4 | Length of the entries |
| 16 | 8 | Group number, up by one each time, continuing across WAL files |
| 24 | | Entries |

Values can hold any bytes, even a copy of another WAL file. With one fixed marker, such a
value in a half-written commit could look like a real group, and the store would refuse to
open after a harmless crash. A random marker for each file prevents that. A copy of the same
file does no harm either, because its group numbers are lower.

Each entry is one commit:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | Commit number within the store, up by one each time. Any gap is damage |
| 8 | 1 | Kind, always `1` |
| 9 | 3 | Reserved, `0` |
| 12 | 4 | Length of the changes |
| 16 | | Changes |

Each change:

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | Kind: `1` Put, `2` Delete, `3` Put large |
| 1 | 2 | Key length |
| 3 | 4 | Value length, `0` for Delete |
| 7 | | Key, then the value |

For Put, the value is the bytes as sent, and it can be empty. For Put large, it says where the
bytes are:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | Owner number |
| 8 | 8 | Length of the value |
| 16 | | Slot ranges in order, each a first slot (4) and a count (4) |

A commit holds each key at most once, with its last value. Which slots it frees is not written
down, because it follows from the commits before it.

### Page file

The first slot holds only the file header. In every other slot that is in use, each of its
sixteen 4 KiB blocks looks like this. Blocks after the owner's last one are not written and can
hold anything.

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | Checksum of the rest of the block |
| 4 | 4 | Block number within the owner, starting at 0 |
| 8 | 8 | Owner number |
| 16 | 4,080 | Data, filled up with zeros in the last block |

Each sorted table and each large value has its own owner number. A block that is half-written,
in the wrong place or left over from an earlier owner is therefore always noticed. Blocks and
slots line up with the 4 KiB pages that SSDs and operating systems use.

A slot number has 32 bits, which allows 256 TiB per store. Because any block can be found
directly, a later version could also resume a broken download from the middle.

### Sorted table

A table is a row of blocks: first the objects, then the index and the filter together, and
then one block for the footer.

**Objects** are sorted by hash, then by the bytes of the key. Each key is there once. They form
one long row of bytes, which is cut into blocks, so an object can continue into the next block. Each
of these blocks starts with 2 bytes: where in the block the first new object starts, counted from
byte 2, or `65535` if none does. For each object:

| Field | Size |
|---|---|
| Kind: `1` Put, `2` Delete, `3` Put large | 1 byte |
| Key length | 1 to 3 bytes |
| Commit number, as the distance from the one in the footer | 1 byte or more |
| Value length, only for Put | 1 byte or more |
| Key, then value. For Put large, the owner number (8) of the large value | |

These numbers use 7 bits of each byte, lowest first. The top bit is set in all but the last
byte. A small object costs 4 to 8 bytes on top of its key and value.

**The index** has one entry for each block in which an object starts:

| Field | Size |
|---|---|
| Number of blocks skipped since the last entry, times 2, plus 1 if a key follows | 1 byte or more |
| Hash of the first object that starts in the block | 8 bytes |
| Its key length and key, only if the object before it has the same hash | |

In front is the number of entries, in 1 byte or more. The search gives exactly one block, so a
small object needs one 4 KiB read, or two if it continues into the next block.

**The filter** is a Bloom filter with 10 bits for each key and 7 probes. It rules out more than
99% of the keys that are not in the table. An empty one means that there is no filter, as in the
deepest level. It uses the hash of the whole key, because all keys with the same partition key have the
same place in the sort order.

**The footer:**

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | Flags, `0` for now, kept for compression |
| 4 | 4 | Number of blocks with objects |
| 8 | 8 | Length of the objects |
| 16 | 8 | The commit number from which the objects save the distance. None of them is lower |
| 24 | 4 | Length of the index |
| 28 | 4 | Length of the filter |

A new table is as large as the memory table it comes from, about 60 MiB for objects of 100 bytes
and up to about 190 MiB for medium-sized values. A table in a level usually has between 48 and
96 MiB. The last one of a range can be smaller.

### Manifest

The manifest uses the same groups as the WAL, starting with group 1. Each group is one complete
change, so for example a finished compaction happens entirely or not at all. Its entries:

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | Kind |
| 1 | 3 | Reserved, `0` |
| 4 | 4 | Length of the rest |
| 8 | | The rest, depending on the kind |

| Kind | The rest |
|---|---|
| `1` Table added | Number of keys (4) and of deletes among them (4), lowest commit number (8), up to which number it is cleared (8) and was read (8), level (1), reserved (1), start, place |
| `2` Table removed | Owner number (8) |
| `3` WAL start | Number of the first WAL file that is still needed (8), number of its first group (8) |
| `4` Saved | Last commit number in sorted tables (8) |
| `5` Table start | Owner number (8), start |
| `6` Large value | Long hash of the key (16), place |
| `7` No large value | Long hash of the key (16) |
| `14` Table replaced | Owner number of the table before (8), then the same as for `1`. The new one takes its place, also in the order. If it is the same table, only its two last numbers are new |

A place is an owner number (8), a size in bytes (8), and its slots in order: first slot (4) and count
(4), for each row of slots next to each other. In the WAL, a large value is saved in the same way.

A start says from which point in the sort order on a table counts: the length of a key (2), a hash
(8) and the key. Without a key, it is before all keys with that hash. In a level, a table ends where
the next one starts, so a key is only needed where a large partition key is split between two tables.

The deepest level is `1`. New tables have level `0`, and are listed from oldest to newest.

The long hash of a key is SipHash-2-4 with 128 bits and the store's secret. Large values are recorded
when their memory table is saved. Until then, they are only in the WAL.

The numbers up to which a table is cleared and was read are those of
[Clearing out](#clearing-out-what-is-not-needed). They are `0` as long as everything is needed.

When a manifest grows large, it is read back, and a new one with only the current list is
written, flushed and renamed over it. The list itself is not kept in memory. A crash leaves
either the old one or the new one, and both say the same.

The end of a manifest can be damaged so that it looks like an unfinished change. If that change
saved a memory table, its WAL file is gone by then, so the store notices that something is missing
and does not open. If it was a merge, the store can open with the tables from before, which hold the
same data. If their slots have new data by then, that is noticed as damage.

### Limits

| Item | Limit |
|---|---|
| Key, together with its partition key if there is one | 65,529 bytes of any kind. Each part has at least 1 |
| Name of a collection | 1 to 255 bytes of UTF-8, without control characters |
| Collections | 10,000. The whole list is written each time that one is created |
| Value | 0 bytes to 1 GiB. The upper limit is a setting, not part of the format |
| A commit | 64 MiB, keys included. A large value counts as its pointer |
| One store | The size limit it is given, from 4 GiB to 256 TiB |
| Stores | 65,535. In practice, there are as many as a machine has volumes |

A 1 GiB value will still have to be sent to every copy.

## Recovery

**Open.** First, the newest `STORE` file says which stores belong to the database, and which collections
there are. Then all stores are opened at the same time. Each one reads its manifest, then replays its WAL
from the file where the manifest says to start. Startup time depends on the WAL and the number of large values, not on the size
of the database. Older WAL files and unfinished files that a crash left behind are deleted.

Replay stops at the first group that is incomplete or fails its checksum:

- If a valid group with a higher number appears anywhere later, or a later WAL file
  exists, the bad group had already been flushed. That is damage, and opening the
  store fails with the position.
- If not, it is an unfinished commit from a crash. It is ignored, and the caller can
  see how many bytes were ignored.

The first write after opening cuts off that leftover tail and flushes before adding
anything. Otherwise it would later look like damage.

Opening also writes the last good group again and flushes it, in the WAL and in the manifest,
along with the names of the files and the `STORE` file. If a program was killed before its flush, the operating
system can still show a commit that is not on the disk yet. Without this, readers could see that
commit, and a power cut could then take it away. Writing it again matters because Linux may not
repeat a flush that failed.

One flush per group is enough. The checksum covers the whole group, so a half-written
group is never valid, and the next group is only written after the flush.

One case cannot be told apart: damage to the very last group looks like a crash. It
is ignored and reported as unfinished.

**A commit that fails without a crash:**

- If writing fails, the WAL is cut back to its previous length and flushed. The changes stay
  pending and the commit can be tried again. Without that flush, a power cut could bring back a
  commit that was reported as not saved.
- If a flush or the cut itself fails, it is not certain what reached the disk. The
  caller is told the result is unknown, and that store refuses writes until it is
  reopened. Other stores carry on. A failed flush of the page file or the manifest stops
  the store in the same way. Uploads that are still running then fail, and their values were never
  part of a commit.

All of this relies on the SSD keeping what it reports as flushed.

## Several machines

These parts come last, but the design above has to leave room for them.

**Copies.** Each shard has three copies on three different machines, never two on the
same machine. The copies agree using Raft. A write succeeds once two of the three
have flushed it, large value included, so a shard survives losing one machine. If two are
down, it stops accepting writes instead of risking wrong data.

**One log, not two.** Raft needs its own ordered log for each shard. The store's WAL
serves as that log for all of its shards, so a change is logged once per copy. Shards get numbers for
this, and entries say which shard they belong to. TiKV's
[Raft Engine](https://github.com/tikv/raft-engine) also shares one log among many
shards. This has three effects:

- A change goes into the memory table only after most copies have it.
- An entry can be replaced by a later one with the same shard and commit number.
- WAL files are kept until the other copies have caught up. A copy that falls too far
  behind gets a fresh copy of the shard instead, so it cannot fill the disk.

**Large values** are passed on to the other copies while the upload is still arriving. A
machine confirms a change only when it has flushed both the WAL entry and the value's data. If
it has the entry but not the data, it fetches the data from another copy first. Slot numbers
differ on every machine, so copies share only the key and the data, and each records its own
slots. A large value's slots stay in use as long as another copy still needs them.

**A full copy.** If one machine's SSD is full, its shards have one less working copy. Shards
therefore move to other machines at the warning level, before that happens.

**Reads** go to the shard's lead copy, which first confirms that it still leads.

**After an SSD failure,** its shards are rebuilt on another machine as new
copies. They must not restart empty under their old identity, because Raft could then
forget writes it had already accepted.

**Who owns what.** A small group of machines keeps the shared list of shards and their
locations, also using Raft. Which SSD holds a shard is each machine's own business.

**Raft library.** An existing one, not our own. Candidates are
[openraft](https://github.com/databendlabs/openraft), which runs on Tokio but whose API may
still change before 1.0, and [raft-rs](https://github.com/tikv/raft-rs), which leaves the log,
storage and network to us. Neither has been tried yet.

## Library API

Everything that may need the disk is `async`. It works with any async runtime.

```rust
let db = Database::open("my-data").await?;
// Finds a collection with exactly these keys, or makes it. If it has other ones, that is an error.
let orders = db.collection::<Order>("orders").await?;           // structs
let photos = db.files("photos", ("user", "name")).await?;       // plain bytes, with the names of their keys

orders.insert(&order).await?;                          // `Exists` if there is one. Each of these is a commit of its own
orders.put(&order).await?;                             // whether there is one or not
let order = orders.get(("user1", 17)).await?;          // partition key and ID
orders.update(("user1", 17), |order| order.price = 60).await?;   // `NotFound` if there is none
let was_there = orders.delete(("user1", 16)).await?;
let mut all = orders.list("user1")?;                   // or `list_all()?`, then `all.next().await?`

photos.insert(("user1", "beach.jpg"), stream, size).await?;      // also `put`, `get`, `delete` and lists
let photo = photos.get_stream(("user1", "beach.jpg")).await?;

let mut t = db.transaction();                          // all or nothing, one SSD, one flush
t.update(&orders, ("user1", 17), |order| order.price = 60).await?;   // reads right away
t.put_file(&photos, ("user1", "beach.jpg"), stream, size).await?;    // is on the disk before the commit
t.commit().await?;                                     // `Changed` or `Exists` if somebody was faster
```

- **An address** is always written in the same way: a pair, or only the ID. The compiler checks it for structs. For
  files, a wrong type or number of parts is an error, and so is an empty key.
- **All changes of a transaction** need the same partition key, and each object can be changed only once. Other
  changes are refused right when they are added, and those before are kept. The partition keys themselves
  are compared, not their hashes. Collections of another database are refused at `commit`.
- **A transaction does not see its own changes.** `update` reads what is saved.
- **`insert` of a file** first looks whether there is one already, so nobody uploads it for nothing. The commit checks it
  again.
- **A collection is a small handle** that can be cloned and kept in a struct. It does not keep the database
  open. After `close`, it gives `Unavailable`. Memory and folders are free all the same.
- **Saving while the database closes.** A commit either gets into the queue before that and is saved, or it
  gives `Unavailable` and nothing has changed.
- **`close`** waits for the commits that are in the queues and for a collection that is just being
  created or deleted, but never for a client. Uploads and downloads that have begun give an error. Others can
  still have the database then, and use it or close it too. When one of them has closed it, its folders are
  free, and everything gives `Unavailable`. Its memory is free once nobody has it any more.

| Operation of the database | Result |
|---|---|
| `open(folder)`, `open(config file)`, `open_with(folders, options)` | Opens the database, creating it if needed. Each folder has a size limit |
| `collection`, `files`, `transaction` | See above |
| `names()` | The names of all collections |
| `drop_collection(name)` | Deletes a collection with everything in it, and gives whether there was one |
| `compact()` | Forces a full compaction, and waits for it |
| `stores()` | Each store's limit, used and free space, and state |
| `set_limit(store, size)` | Changes a store's size limit |
| `missing()`, `recovery()` | Which stores are missing, and what was found when it was opened |
| `close()` | Finishes the commits that are waiting, stops the threads and unlocks the folders |

What a list promises is in [Listing](#listing), and which keys there can be in [Structs](#structs).

## HTTP API

A sketch from before there were collections and structs. Where the collection and the partition key go, and
what becomes of the `Content-Type` now that there are no data types, is settled when the server is built:

| Request | Effect |
|---|---|
| `GET /keys/{key}` | Streams the value, with its data type as the `Content-Type` |
| `PUT /keys/{key}` | Streams the body in and saves it as one commit, with its `Content-Type` as the data type |
| `DELETE /keys/{key}` | Deletes the key |
| `GET /keys` | Streams all keys, one per line, written as they would be in a URL |
| `GET /export` | Streams all records |
| `POST /import` | Streams many records in, saved in batches |
| `POST /query` | Runs one or more queries, one per line |
| `GET /metrics` | Space, speed and error numbers for monitoring tools |

- Values are stored and returned exactly as sent. HTTP's name for plain bytes is
  `application/octet-stream`, so that is saved as `block`, and a `block` is returned as that. An
  upload without a `Content-Type` is also saved as `block`.
- An upload that uses `Content-Encoding` is refused with 415. Its bytes are compressed, so the
  data type would not describe them.
- A value labelled as a web page must not run scripts as if it belonged to the server. Every
  download therefore tells browsers to trust the label and to open the value in a sandbox.
- In the answer to `/query`, each result starts with its length, because a value can contain
  line breaks. The exact format is settled in step 9.
- Changes not committed by the end of a `/query` request are discarded.
- A missing key gives 404. The other codes are listed under [Errors](#errors). A write to a
  full store is refused before the body is read if its size is known.
- HTTP libraries limit the length of a URL, so very long keys have to go through `/import`
  or `/query`.

Import and export use the same simple format, one record after another:

| Offset | Size | Field |
|---|---|---|
| 0 | 2 | Key length |
| 2 | 1 | Data type length. `0` means `block` |
| 3 | 1 | Reserved, `0` |
| 4 | 8 | Value length |
| 12 | | Key, then the data type, then the value |

A last record of 12 zero bytes marks the end, so a file that was cut off is noticed.

## Command line

The program `staticdb` looks into a database and changes it. Every command is one sentence, and [Commands](#commands) has all
of them with their answers. It does one sentence (`staticdb my-data "get orders"`), or one after the other from a person or a
file (`staticdb my-data`).

- **It never makes a database by accident.** Only `new` does, right after the folders. If a folder has no database, or a
  command is misspelled, that is an error, and nothing is made.
- **Each change is a commit of its own,** except between `begin` and `commit`. Sentences from a file end at the first problem,
  with its line. Then the program has failed, so scripts can notice it.
- **It uses the same collections as programs.** An object that it makes has all its fields in the order in which they were
  written, the keys too, as MessagePack like those of [structs](#structs).
- **Files are streams,** in both directions. A copy that fails leaves nothing behind, and a file on the computer is never
  replaced.
- **Nothing in an object can control the terminal.** Control characters are written like `\u001b`.
- **Limits.** They are given when the database is opened, and are not saved in it. A
  [config file](./api.md#config-file) gives every program the same ones. With folders only, the command line uses the normal
  limit, which is 80% of each disk.

It took the place of the query language that was sketched here, which was like the one of the C++ version. Not possible yet:
what is in [Left out for now](#left-out-for-now).

## Code layout

A Rust workspace under `crates/`:

| Crate | Contents | Knows nothing about | Added in |
|---|---|---|---|
| `staticdb-types` | Keys and what is hashed in them, partitions, objects, errors | Files | Step 6 |
| `staticdb-bitmap` | Which numbers are free, for the slots of the page file | Everything else | Step 6 |
| `staticdb-files` | Everything that touches files: the disk, the page file with its places, files made of checked groups. For tests, a disk that can fail or lose power | Keys and commits | Step 6 |
| `staticdb-disk` | One store on one SSD: WAL, memory tables, sorted tables, merging, large values, threads | Other stores, collections and partition keys | Step 6 |
| `staticdb-store` | The whole database: collections and addresses, and which store has what | What is inside a store | Step 6 |
| `staticdb` | The API for programs: turns structs into bytes and back | Where data is | Step 1 |
| `staticdb-derive` | The macro that says by which fields a struct is found | Everything else | Step 6 |
| `staticdb-cli` | The program for the [command line](#command-line). Reads sentences, and shows objects as tables and JSON | Where data is | Step 1 |
| `staticdb-server` | HTTP server, later replication and cluster | | Step 9 |
| `staticdb-python` | The Python package, using PyO3. Turns the objects of dataclasses into bytes and back | Where data is | Step 6 |

```
staticdb, staticdb-python, staticdb-cli ──► staticdb-store ──► staticdb-disk ──► staticdb-files ──► staticdb-bitmap
                                                  └── opens the disks, and has the list of collections

All but staticdb-bitmap also use staticdb-types.
```

Rules for the borders between the crates:

- **Only downwards.** A crate uses the ones below it, and never the other way round. The compiler
  makes sure of that. Inside a crate, modules do not use each other in circles either.
- **Each file format stays inside the crate that writes the file.** `staticdb-disk` has the WAL, the
  manifest and the sorted tables. `staticdb-store` has the `STORE` file.
  `staticdb-files` only knows headers, groups and places. Only it knows slots and blocks, and
  `staticdb-bitmap` below it knows nothing but numbers.
- **What a key looks like** is known in two places. `staticdb-types` knows that it can start with a field
  that is hashed, and makes and reads that. One module of `staticdb-store` knows what comes after it.
- **Data is shared as the types of `staticdb-types`,** or as handles that say nothing about what is
  behind them, such as `Upload` and `ValueStream`.
- **Programs only use `staticdb`,** or the Python package. They pass on what programs need from the others.
  Those can change at any time.
- **Tests that have to look inside** use the feature `testing` of the lower crates. It is never on in
  a normal build.

The license stays GPL v3.

## Rust structure

All of these modules exist. The code samples are sketches.

### Modules

Roughly from the top layer down:

| Crate | Module | Job |
|---|---|---|
| `staticdb` | `database`, `collection`, `files`, `transaction` | What programs use |
| | `record` | Structs and their bytes |
| | `key` | Which types a partition key or an ID can have |
| `staticdb-cli` | `sentence` | Turns a sentence into what somebody wants. Knows no database |
| | `shell` | Asks for sentences and does them |
| | `place` | Which objects a sentence is about |
| | `values`, `table` | Values as MessagePack, JSON and text, and tables of them |
| `staticdb-store` | `database`, `collection`, `changes` | The same for bytes |
| | `options`, `config` | How a database is opened: folders and settings, and the config file with them |
| | `address` | Where an object is, and the key that the disk gets for it |
| | `listing` | Lists over all disks |
| | `collections` | What kinds of collections there are, and those that can be used, by their names |
| | `partitions` | Which partition a key is in, and the table of who has which partition |
| | `placement` | Who gets a partition in a new database |
| | `router` | Finds the store for each partition key, and puts commits into the queues |
| | `opening` | Opens all stores |
| | `members` | The `STORE` files: which stores belong to a database, who has which partitions, and which collections there are. Makes a new database |
| `staticdb-disk` | `worker` | A store's threads and queues. This is the store that others use |
| | `stream` | Values as streams, for upload and download |
| | `buffers` | The pool of buffers for streams |
| | `store` | A store's logic: `opening` and recovery, `commits`, their `checks`, `clearing`, `listing`, and in `shared` reading, saving tables and merging |
| | `clearing` | Asks for keys whether they are still needed, and what is known about each table |
| | `compaction` | Chooses and merges sorted tables |
| | `levels` | Which sorted tables there are, and which of them can hold a key |
| | `memtable` | Recent changes in memory |
| | `cache` | Objects in memory that are in sorted tables too |
| | `table` | Builds and reads sorted tables. Keeps their indexes and filters in memory |
| | `large` | Which key has which large value |
| | `space` | How much space a store may take, and when it is full |
| | `manifest` | Which tables and places are in use |
| | `wal`, `entries` | Writes and replays the WAL, and what its entries look like |
| | `changes` | The changes of a commit |
| `staticdb-files` | `log`, `groups` | A file of groups with one flush each, used for the WAL and the manifest |
| | `pages` | Places in `pages.dat`: takes their room, writes and reads them in checked blocks |
| | `slots` | Who has which slots, so that none has two owners |
| | `disk` | The only module that touches files. Tests swap in a fake one |
| `staticdb-bitmap` | | The map of free slots |
| `staticdb-types` | `hash`, `partition` | What is hashed in a key, and which partition that is |
| | `object`, `error`, `bytes` | Keys, versions and numbers of commits, all errors, and reading numbers from files |

### Tokio and threads

Tokio does the waiting, and ordinary threads do the disk work. Most operating systems have no
async file calls, so [`tokio::fs`](https://docs.rs/tokio/latest/tokio/fs/) runs blocking calls
on a thread pool that everything shares. With our own threads, a slow SSD holds up only itself,
and one writer can save many commits with one flush.

| Work | Runs on |
|---|---|
| HTTP, traffic between machines, Raft, timeouts | Tokio |
| Waiting for a commit or a read | Tokio |
| WAL | 1 writer thread per store |
| Reading slots, lists, and writing uploads | 16 disk threads per store, each with `pages.dat` opened for itself |
| Flushing uploads | 1 thread per store. All uploads that wait at the same time share one flush |
| Saving full memory tables | 1 thread per store. A second one puts the objects in the cache meanwhile |
| Merging sorted tables | 1 thread per store, which uses up to 4 more during a step |
| Creating and deleting a collection, opening and closing | A thread that ends when it is done |

The thread counts are starting values, to be tuned by measuring. On Windows, reads through one
open file run one at a time. In a test, 16 threads sharing one were no faster than a single
thread, and about 25 times faster with one each.

Passing a read to a disk thread costs a single caller about 40 µs. With 16 callers the cost no
longer shows, because nearly all of the time goes into the read itself. With 64 threads instead
of 16, 256 callers got about 30% more reads from an SSD.

The two sides meet in Tokio channels, which work from async code and from ordinary threads:

```rust
// Async side. Waiting here does not hold a thread.
async fn commit(&self, changes: Changes) -> Result<CommitNo, Error> {
    let (reply, result) = oneshot::channel();
    self.writer.send(Job { changes, reply }).await.map_err(|_| Error::Unavailable)?;
    result.await.map_err(|_| Error::ResultUnknown)?
}

// Writer thread, one per store.
while jobs.blocking_recv_many(&mut waiting, 1024) > 0 {
    // Split into groups of at most 64 MiB. One WAL write and one flush for each,
    // then update the memory table and answer.
}
```

The engine uses Tokio's channels, its semaphore and its `AsyncRead` trait. It does not use
Tokio's files or timers and starts no Tokio tasks, so it does not need a Tokio runtime to be
running. Timeouts belong to the server.

Rules that keep the two sides apart:

- **No file calls on Tokio's threads.** Whatever is already in memory is answered directly.
- **A disk thread never waits for a client.** Every piece of an upload or download is a job of
  its own. Otherwise 16 stalled downloads would block every other read from that SSD.
- **Locks that async code takes cover only short work in memory,** and are never held across an
  `.await`. Clippy warns about that with the settings this repository already has. Some locks
  between the disk threads are held during disk work, such as the one for the manifest.
- **Closing ends the threads,** whoever still has a store. The queues are closed after the last commit
  that was not refused, so everybody gets an answer.
- **One manifest change at a time.** Several threads can ask for one, so a lock guards it.
- **Logic and threads are separate.** `store` is plain code, and `worker` only calls it. Tests
  can run the same code on one thread and repeat a failed random test exactly.

### Stream readers

Values are streamed with Tokio's own reader types. `set_stream` accepts anything that
implements `AsyncRead`, and `get_stream` returns something that does. HTTP bodies, files,
sockets and test data then all work the same way.

```
upload     HTTP body → StreamReader → set_stream → buffer → disk thread → slots
download   slots → disk thread → buffer → get_stream → ReaderStream → HTTP body
```

[`StreamReader`](https://docs.rs/tokio-util/latest/tokio_util/io/struct.StreamReader.html) and
[`ReaderStream`](https://docs.rs/tokio-util/latest/tokio_util/io/struct.ReaderStream.html) come
from `tokio-util` and connect an HTTP body to a reader:

```rust
// Upload
session.set_stream(key, StreamReader::new(body), content_type, size).await?;
session.commit().await?;

// Download
let value = session.get_stream(key).await?;
let body = ReaderStream::with_capacity(value, 64 * 1024);
```

- **Large pieces.** The disk is read and written one buffer at a time, 255 KiB, which is four slots.
  `ReaderStream` reads only 4 KiB at a time by default, so the server sets a larger size.
- **Reading ahead.** While one buffer is being sent, the other one is already being filled.
- **An honest reader.** The buffers are not wiped before they are used again. A reader that claims to
  have written more bytes than it did would get old bytes of other values into its own. Tokio's own
  readers do not do that.
- **A broken connection is an error, not the end.** `StreamReader` passes the network error on,
  so the upload is dropped. In a download, a damaged block gives a read error, and the server
  cuts the connection.
- **A reader that just stops looks finished.** Any bytes are a valid value, so the database
  cannot tell that some are missing. HTTP says whether a body is complete. Other callers should
  give the size if they know it.

### Cancelled requests

When a client disconnects or a request times out, Tokio drops the request at whatever
`.await` it had reached. Disk work that has started still carries on. So:

- A disk job owns everything it uses, including its buffer and a share of its slots. Slots become free
  only when the last job and the last reader are done with them, and a buffer when its job is.
- Giving slots back changes only memory, because code that runs on a drop cannot wait.
- A commit that is already queued is not taken back. It may still be saved, the caller does not
  learn the result, and the session no longer holds those changes.
- Dropping the database without `close()` loses no confirmed commit, but the folders stay
  locked until its threads have finished.

### Mistakes the compiler catches

- **Two owners for one slot.** Taking slots gives a `Slots` value that cannot be copied. If an
  upload fails, dropping it gives the slots back. A commit hands them over to the store.
- **Committing data that is not flushed.** An upload becomes a value that a commit accepts only
  with a `Flushed`, and the only way to get one is to flush:

  ```rust
  impl UnflushedValue {
      fn after(self, flushed: &Flushed) -> Arc<Large>;
  }
  ```

- **Mixed-up numbers.** The numbers of owners, commits and collections, partitions, versions and key hashes
  are separate types.

The compiler does not catch wrong calculations or steps in the wrong order around a crash.
The tests below are for those.

### Errors

There is one error type. The server turns it into HTTP codes:

| Error | HTTP | Meaning |
|---|---|---|
| `Invalid` | 400 | Bad address, name, query or import, two partition keys in one commit, or a size that does not match |
| `Config` | none | The config file cannot be used. The error names the line |
| `Input` | none | The value could not be read from its stream, usually because the client is gone |
| `TooLarge` | 413 | The key, value or commit is over its limit |
| `Damaged` | 500 | A checksum is wrong. The error names the file and position |
| `ResultUnknown` | 500 | The change may or may not have been saved, or the collection created |
| `NotSaved` | 503 | Writing failed and nothing changed. It is safe to try again |
| `Changed` | 412 | The commit is based on an older version of an object. Nothing changed |
| `Exists` | 409 | There is an object with these keys already, so it cannot be inserted. Nothing changed |
| `NotFound` | 404 | There is no object with these keys, so it cannot be updated |
| `Struct` | 422 | A struct and its bytes do not fit together. The disk is not damaged |
| `Unavailable` | 503 | The SSD is missing, its store has stopped accepting writes, or the database is closed |
| `StoreFull` | 507 | The store is full. From step 6 on, the error names it |
| `Io` | 500 | The disk could not be read or used |

A missing key is not an error in the library. It is an empty result. Opening a database can
also fail because it is locked, in the old format, or missing a store. Those errors never reach
HTTP.

### Dependencies

| Crate | Used for | Used by |
|---|---|---|
| `tokio` | Channels, semaphore and `AsyncRead` in the engine. The full runtime in the server, a small one in the shell | All |
| `tokio-util` | `StreamReader` and `ReaderStream` | Server |
| `crc32fast` | Checksums | Disk, database |
| `siphasher` | The key hash | Types |
| `pyo3` | Lets Python call Rust | Python package |
| `toml` | Reads the config file | Database |
| `getrandom` | The database ID, the hash secret, file markers and the start of the owner numbers | Disk |
| `fs4` | How much space is free on the SSD, and reserving it on Linux | Disk |
| `mimalloc` | A faster memory allocator for the unit tests | Tests of the engine and the database |

Each is added in the step that first needs it. The bundled `json.hpp` needs no replacement.
Tokio 1.55 and `tokio-util` 0.7.20 need Rust 1.85, and this workspace already asks for 1.89.
Our own code stays free of `unsafe`.

## Steps

Part one gives a complete database on one machine, usable over HTTP. Part two is only
two steps, but they are the hardest.

**Part one: one machine**

1. **Setup.** Done.
2. **WAL and memory table.** Done. One store with one shard, using the final WAL format and
   hashed keys, with the writer thread, an async `commit` and the folder lock. The tests run on Linux and
   on Windows.
3. **Page file, sorted tables and manifest.** Done. Data can be larger than memory, and opening
   replays only recent changes.
4. **Compaction.** Done. Old data no longer takes up space for good, and reads look in only a few
   tables.
5. **Large values and space limits.** Done. Large values are streamed in and out with little
   memory, each store stays under its size limit, and a full one can be emptied and used again.
6. **Several SSDs.** Done. A database uses all SSDs that it gets. The library is split into several crates, and
   was made simpler with [collections, partition keys and structs](#collections-and-partition-keys).
   Tested with only one real SSD.
7. **Listing, and simpler commands and API.** Done, see
   [Simpler commands and API](#simpler-commands-and-api).
   All of a large collection can be listed with little memory, while others save.
8. **Command-line shell.** Done. Every command is a sentence.
9. **HTTP server.** The requests above, with login and encrypted connections.
   Done when the streaming tests below pass and the shell can use a remote database.
10. **Python package and cleanup.** The [package](#python-package) for a database on the same machine is done. What is
    left is remote access. The C++ and Django code is removed.
    Done when the README examples run in Rust, in Python and over HTTP.

**Part two: several machines**

11. **Replication.** Three copies of each shard, using Raft.
    Done when stopping any one machine loses no committed data and writes continue.
12. **Cluster.** Adding machines, moving shards between them and balancing.
    Done when a cluster can grow and lose a machine while in use.

The Django site is not ported. Its `views.py` is blank in every commit, but a compiled copy of it from 2017 is in the
history. It is about 90 lines for Python 2: a login page, and a page with a box for queries that went to the C++
engine. All visitors shared one open database, and one address ran queries without a login. A page like that can come
back with the HTTP server, but nothing of the code can be used.

## Testing

GitHub runs all tests for every pull request to `master`, on Linux and on Windows, with Python 3.10 and 3.14, and with other random
databases each time. It cannot be merged before they pass. See `.github/workflows/tests.yml`.

`cargo test` runs everything. `cargo run --release --example speed -- <new folder>` measures
the disk that the folder is on.

**WAL**

- **Power cuts.** Cut the power at every single step. The test disk then keeps only what was
  flushed, plus a random part of the rest. No confirmed commit may be missing. A name only counts as
  flushed if both its file and its folder were, so the same tests are right for Windows and Linux.
- **Killed programs.** Kill a real program while it commits, and check its data.
- **Cut-off commits.** Cut the WAL at every byte of the last group. Each time, the
  store must open in either the old state or the new one.
- **Damaged bytes.** Flip single bytes. Opening must fail, except in the last group,
  which must be reported as unfinished. A wrong value must never be returned.
- **Any bytes.** Store empty values, every possible byte, and copies of StaticDB's own files,
  then cut the WAL inside them. Values must come back unchanged, and nothing
  inside a value may ever be taken for a real group.
- **Failed writes.** Make writes and flushes fail partway. The store must follow the
  rules above and never lose an earlier commit.
- **Random operations.** Run thousands of random operations, with reopens, against both
  the database and a plain in-memory map. They must always agree.

**Lowest layer**

These need nothing above them:

- **Map of free slots.** Every way in which ten numbers can be in use, and long random use, against a
  simple list.
- **Places.** Cut the power and fail at every step. What was flushed is always there, and anything else
  is either right or noticed. Many threads, random use with restarts, and every wrong or damaged block.
- **Log.** Cut the power, and fail in every way in which a disk can, at every step. What was confirmed is
  there, what was not is never half there, and what was found once stays. Damage at each byte.
- **Real disk.** The same steps on a real disk and on the one for tests have to give the same.
- **Deliberate breaks.** Twelve safety rules were broken, one at a time. The tests noticed eleven. The
  twelfth turned out to be a line that did nothing, and is gone.

**Slots**

- **Small objects.** Store many small objects, some under one large partition key. Every one must
  be found, and the memory for indexes and filters must stay under its limit.
- **Random use.** Add and remove tables thousands of times, with failures, crashes and reopens,
  against a simple model. No slot may ever have two owners, and none may be lost.
- **Tables.** Objects of every size, also around the size of a block and under large partition keys, must
  come back unchanged. A damaged block must give an error for the keys in it and for no others. One
  with nothing but filter must give none.
- **Saving a table.** Fail and cut the power at every step. Nothing may be lost, and commits must
  work again once the SSD does.
- **Reuse.** Replace and delete data many times over. The page file must stop growing.
- **Merging.** Fail and cut the power at every step. Every key must keep its newest value, no
  deleted key may come back, and each table must be where it belongs.
- **Slots still being read.** Free data while it is being read. Its slots must not be reused until
  the read ends.

**Memory**

- **The cache alone.** Random use against a simple model, in which it may never have anything but the
  newest version. Its limit is never passed, and what is read often survives a flood of other objects.
- **Slow reads.** A read begins and ends at every possible moment while its key is changed, saved,
  and merged. It must never give or leave behind something old.
- **Failures.** Fail at every step of saving a memory table. The cache has to change before anything else
  does.
- **Never back in time.** Threads read numbers that only go up, while tables are saved and merged. Nobody
  may ever see a lower number than before.
- **Different limits.** The random tests of a disk and of the whole database run with no cache, a tiny
  one and one with room for everything. After each step, all that is in it is compared with the tables.
- **Deliberate breaks.** Seventeen rules were broken, one at a time. The tests noticed sixteen at once, and
  the last one after a test for it was added.

**Versions**

- **Step by step.** A commit is looked up and has its turn at every possible moment while its object is
  changed, saved as a table and merged. The right version always passes and any other one fails,
  wherever the object is. If it fails, nothing is written.
- **In one group.** A hundred commits are based on the same version, and one of them is saved. Each is
  based on the one before, with failing ones in between.
- **Failures.** Fail at every step of saving a group with checks.
- **With the whole database.** Tasks raise the same numbers in several collections, also while collections are
  deleted, disks are full and the power goes off. After opening again, old versions still never fit.
- **Nothing is lost.** Many tasks raise the same few numbers by reading, checking and trying again, while
  tables are saved and merged all the time. At the end, the numbers have to be exactly right. The same
  with failures and power cuts, where only the last save of each number may be unknown.
- **Random use.** The random tests of a disk also use checks, right and wrong ones, some of them looked
  up long before. After each step, all versions are compared with a simple model.
- **A table is saved at the same moment** in which the writer looks for newer changes, thousands of times.
- **Deliberate breaks.** Twenty-four rules were broken, one at a time. The tests noticed twenty-three at
  once, and the last one after a test for it was added.

**[Clearing out](#clearing-out-what-is-not-needed)**

- **The central check.** After each step of most tests, everything on every disk is really read: all
  tables, memory tables and the list of large values. Nothing may be there that was not needed at
  a number that the disk has ever said, also before a crash.
- **Step by step.** Exactly a tenth and a byte less, only deletes, only large values, everything and nothing.
  The number goes up while a table is read, merged or saved. The function panics, a table is damaged, there
  is no room, and there is always something to merge.
- **Power cuts and failures** in every way in which a disk can fail, at every step of clearing out two
  collections. Afterwards nothing that is needed is missing, no slot is lost, and a new pass finishes, also
  after another crash in the middle of it.
- **Random use.** The random test of a disk also deletes collections. Once the disk has said that nothing is
  left of one, nothing of it may ever turn up again.
- **With threads.** Many tasks use one collection after another. A disk without anything to do finishes, and
  closing does not wait for it.
- **Deliberate breaks.** Forty-one rules were broken, one at a time. The tests noticed thirty-four at once,
  and the other seven after tests for them were added or made stricter.

**[Listing](#listing)**

- **Every kind of key,** in one and two memory tables, new tables and levels, with older values and deletes below them. All of it,
  some of it, each first field and longer beginnings, with parts of every size. Parts that end exactly at the end, and empty ones.
- **While everything changes.** The random test of a disk always has some lists that go on. Between two of their parts, objects are
  saved and deleted, tables are saved, merged and cleared out, and the disk fails. Each list is compared with all that was there
  since it began. By hand, 60,000 lives were done, in which something changed during 164,000 lists.
- **With threads.** Many tasks list while others replace and delete small and large values. What stays is always there exactly
  once, and everything else has a value that it had during the list.
- **A large value goes** right after its key was found: replaced, deleted, or not needed any more.
- **Never short without an error.** A wrong bit in every block of every table, a disk that fails at each single read, and closing at
  any moment. Afterwards the same list works.
- **Deliberate breaks.** Thirty-two rules were broken, one at a time. The tests noticed thirty-one at once, and the last one after its
  test got larger tables. Fifteen more were chosen by somebody who did not write the code, and all of them were noticed.
- **Over all disks.** Collections of all 24 kinds with the same partition keys, on one to three disks, with parts of every
  size. Each list has exactly what belongs to it, in the right order, also with negative numbers. While others save, replace
  and delete, what stays comes exactly once. The collection is deleted, the database closed or dropped, or a large object
  replaced in the middle, a folder is missing, and each single read fails once. Keys that nobody can have saved are noticed.
- **With random databases.** The [test of a whole database](#testing) has lists that go on while everything else happens, and lists
  everything after each crash.
- **Deliberate breaks of the store.** Forty-three rules about keys, kinds of collections and lists were broken, one at a
  time. The tests noticed forty-one at once. One was missed because each disk had only partitions that come after those of the
  disk before it, so the tests for lists mix them now. The other one was the number of the format version.

**Space limits**

- **Fill it up.** Write until refused. The limit must never be passed, and reads and deletes must
  still work. After deleting, writes must work again.
- **Crash while full.** The store must open again and accept deletes.
- **SSD filled by something else.** The store must refuse writes cleanly and lose nothing.

**Streaming**

- **Broken uploads.** Disconnect before the end, send the wrong size, and crash at many points.
  The key must keep its old value, and every slot must be free again after reopening.
- **Slow uploads.** Leave an upload hanging. Other writes to the same SSD must not slow down.
- **Memory.** Send and fetch values far larger than the memory allowed, many at once. Memory
  use must stay under the cap, and every upload must finish.
- **The pool alone.** Many tasks share a few buffers. There are never too many, nobody else touches one
  that is in use, and whoever waits gets them in order. Every setting that is too small, too large or
  not a whole number of pieces.
- **All buffers come back.** Almost every test of streams checks this at its end: after cancelled
  requests, also while a disk thread works on them, broken inputs, damaged values and closed stores.
- **Nothing old in a value.** Values of every size are uploaded and read right after larger ones, with
  only two buffers.
- **Flushes during an upload.** Their number, that writing goes on meanwhile but no second one starts,
  and one that fails in the middle.
- **Deliberate breaks.** Seventeen rules were broken, one at a time. The tests noticed all of them, but
  one only by chance. It has a test of its own now.
- **Damaged large values.** Flip single bytes. The download must be cut off before the damaged
  block is sent.
- **Replaced while downloading.** The download must finish with the complete old value.
- **Broken imports.** Stop an import anywhere and run it again. The result must match an
  import that was never stopped.

**Waiting and cancelling**

- **Cancelled requests.** Drop requests at every `.await`. No slot may be lost, or reused while
  a disk job is still using it.
- **Stalled downloads.** Stall more downloads than there are disk threads. Other reads from the
  same SSD must carry on.

**Collections and addresses**

- **Addresses.** Many parts that look alike are put together in every way, in several collections with keys of all types. No
  two addresses give the same key, and every key can be read back. Numbers are in order. Every type is refused where another
  one belongs. The longest and the shortest parts, empty
  ones, and parts that are not text. The same on a whole database, in memory and in sorted tables.
- **Creating** a collection on one, two and three disks, with a power cut and every kind of failure at
  every step. The program tries again, wants something else or stops. Then the database is opened again,
  in many cases first without one of its disks. What was confirmed or seen once is there with the same
  number, and all disks have the same list.
- **Random lives,** in which opening is also interrupted. 800 of them are part of the usual tests.
  `COLLECTION_LIVES=<count>` does more. By hand, 60,000 were done, in which
  310,000 collections were created and 32,000 deleted for sure. Nothing was lost or mixed up.
- **Two failures in a row,** and then the newest list is missing. A collection that was used meanwhile is
  also in that list.
- **Damage.** A wrong bit anywhere in the file, and lists that make no sense.
- **Many.** 10,000 collections, and many tasks that create the same ones.
- **Deleting** a collection on one, two and three disks, with a power cut and every kind of failure at every
  step. Then it is tried again, or the database is opened again, in many cases first without one of its
  disks, and commits go on with all collections that can be used. What was deleted for sure never comes
  back, and all others keep every confirmed commit. Commits, slow reads and deletes at the same time, and a
  commit that stands still in the middle.
- **Closing while others save.** Every commit is either saved and answered before `close` returns, or gives
  `Unavailable` and has changed nothing. `close` waits for nobody who stands still.
- **Structs.** All kinds of fields there and back, empty ones and ones over 256 KiB. Fields that are added, gone
  or have another type. Structs that do not fit their collection, or whose keys are empty. The saved bytes are
  compared with fixed ones. Wrong structs do not compile, and the message says why.
- **The same objects at once.** Many tasks in Rust and many threads in Python insert, update, replace and delete the same
  few objects, alone and in transactions over two collections. All that was confirmed is there exactly once in the end:
  numbers add up, and each object was inserted as often as it was deleted, or once more.
- **Python.** Objects with all kinds of fields, all types of keys, wrong types and names, versions, lists, transactions,
  streams, errors, and closing while others save. The example in the README is run as it is. A real program is
  killed, or ends without closing, while eight threads save. Then everything it had confirmed is there. All of
  it runs with Python 3.10 and 3.14. Twenty-five rules about the package and about closing were broken, one at a
  time. The tests noticed twenty-four at once, and the last one after its test was made stricter. Of thirty-five
  rules about the functions of today, in the store, in Rust and in Python, the tests noticed all at once. Two of
  the breaks made a test run for ever, and one of these tests ends by itself now.
- **Command line.** One long session has every sentence and every answer of [Commands](#commands), and is compared word for word. The
  session in the README is a test too. The parser alone gets quotes, names and JSON of all kinds, wrong sentences, and 50,000
  random mixes of words and bytes, which never make it panic. What is written in quotes always comes back as the same text.
  The real program gets sentences from the command line and from files, with every way in which a transaction can end. Lists
  with several pages, with a damaged object in the middle, and with values that a terminal or JSON cannot show. Files that are
  large, damaged or there already. Collections that programs have made, with text, numbers and bytes as keys, are changed and
  read again by the programs, and every other byte is the same. By hand, it was used in a real terminal, in PowerShell and with
  200,000 objects. Of twenty-eight rules that were broken, the tests noticed twenty-seven at once, and the last one after a
  test for it was added.
- **Config file.** Every setting, the normal ones when nothing is given, and the example in the API page. Mistakes of all
  kinds are errors with the right line, and nothing is made then. It is opened from Rust, Python and the command line, with a
  missing folder too.
- **Commits.** Two partition keys, also ones in the same partition, two databases, and collections that are
  kept after closing. Closing while uploads stand still and tasks commit and read.

**Partitions and SSDs**

- **Who has what.** Every `STORE` file in which a partition has no disk, or a disk that does not exist, is
  refused. Each disk gets the share that fits its limit. The same address is always found again, also if the
  folders are given in another order or one is left out.
- **Making a database** on one to three folders is interrupted at every step. Then it is made again or is
  complete.
- **Wrong folders.** One that is missing, foreign, damaged, given twice, or a copy. An empty one in place of
  one that was lost never looks all right, and no folder can be added.
- **Commits at every step.** One commit for each of 24 partition keys on three disks, with small and large
  values. At each step of each disk, the power of all disks goes off, or one disk fails in one of three
  ways, with free and with nearly full disks. Each commit is there completely or not at all, and
  everything works again afterwards.
- **A whole database against a simple model.** Collections of all kinds are created, deleted and listed, commits change several
  objects in several of them, large values are uploaded for one disk and used on another one, disks are nearly full or
  left out, and each life ends in a crash. Then everything on all disks is compared with the model. 120 of
  them, with six lives each, are part of the usual tests. `WORLDS=<first>..<last>` does
  more. By hand, 4,400 were done, with 493,000 confirmed commits and 15,900 deleted collections. In the last 1,200,
  14,000 commits were based on a version. Nothing was lost, and nothing came back.
- **With threads.** Tasks change objects in two collections all the time, and others create collections and
  use them at once.
- **Deliberate breaks.** Thirty-one rules about folders, partitions, collections and commits were broken, one
  at a time. The tests noticed twenty-nine at once, and the last two after their tests were made stricter.
  After everything about moving was gone, twenty-eight rules inside a disk were broken too. The tests noticed
  twenty-six at once, and the last two after tests for them were added. Of forty rules about deleting, the
  tests noticed thirty-seven at once and two after a test for them was added. The last one, that nothing can
  come between looking whether a collection is there and sending the commit, is only noticed if that moment
  is made longer. Of thirty-six rules about structs, versions, closing and the new formats, the tests noticed
  thirty-three at once, and the last three after tests for them were added.
- **Speed.** Measure writes with one, two and more SSDs. This is the check that several
  SSDs actually help.

**Several machines**

- **Simulated cluster.** Run many machines in one test process, with a fake network, disk
  and clock. Drop messages, cut connections and crash machines at random. A write that was
  reported as saved must never disappear.

### Still to test

- **Speed with two real SSDs,** to see whether they are faster than one.
- **Real crashes of the newer parts.** A test in Python kills a real program while it commits. But none was
  killed while a collection was created or deleted, or while something was cleared out. All crashes of
  these are simulated.
- **Lists on a large disk.** The largest one had 185 MB, and everything came from the memory of the operating system.
- **Many collections with names and types of keys.** With 10,000 of them, `STORE` is about 160 KB larger than when creating
  one was measured.
- **Clearing out a large disk.** The largest one had 1 GB. How long it takes with 1 TB, and how much that
  slows down reads that really come from the SSD, was not measured.
- **A disk that cannot read a table** for another reason than damage leaves it alone until the next number
  or the next opening, and tells nobody.
- **A review** of collections, opening and clearing out by somebody who did not write them.
- **Other systems.** On Linux, only the tests run, on GitHub. Nobody has used it there or measured its speed. Nothing was tried on a Mac.

## Building on Windows

Rust's default Windows version needs the Visual Studio Build Tools with the C++
option. Without them, linking fails with ``linker `link.exe` not found``.

## Still to decide

| Question | Needed before |
|---|---|
| Which memory allocator should the server use? On Windows, the tests with many threads ran about eight times faster with `mimalloc` than with the system's own. The system's own one also gets slow with large blocks: with 1 GiB of small objects in the cache, it needs about 30 µs to give out and take back 255 KiB, for one thread at a time. Small blocks alone do not cause that, but holes between them do. Streams take their buffers from the pool, so this does not matter to them any more: 16 callers got 43,000 downloads of 300 KB per second instead of 15,000. `get` still needs a new block for each large value | Step 9 |
| How do programs log in to the server? | Step 9 |
| Which HTTP library? It has to run on Tokio, for example `axum` | Step 9 |
| Which Raft library? | Step 11 |
| How does a copy recover if its last WAL group was damaged after it was confirmed? | Step 11 |

## Why not port the C++ line by line

These problems would come along. The first was confirmed by compiling; the
others come from reading the code and were not tested. The C++ code is
[in the history](https://github.com/SouravDas25/staticDB/tree/063ba2f/legacy) of the repository.

| Problem | Where |
|---|---|
| Does not compile on current GCC (tried with 16.2): `<< std::cout` is used where `std::endl` was meant, in three places | `legacy/src/Engine/DataNode.h` |
| `del key` always fails: the parser stores the name as the value, but delete reads the key | `legacy/src/Parser.h`, `legacy/src/Tokens/BasicTokens.h` |
| Storing to an existing key is an error, so queries can neither update nor delete | `legacy/src/StringMapper.h` |
| A commit writes over the current index before the header points to the new one, so a crash can lose the database | `legacy/src/Engine/Base.h`, `legacy/src/Engine/DataManager.h` |
| The password is stored as plain text and the data is not encrypted | `legacy/src/Engine/DataManager.h` |
