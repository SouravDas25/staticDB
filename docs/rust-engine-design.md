# StaticDB in Rust: design

Status: steps 1 to 5 are done: setup, the WAL with memory tables, sorted tables on disk, merging
them, and large values with a space limit. The code of step 6, several SSDs, is done too, but some of
its tests were put off. See [Still to test](#still-to-test). It will be made simpler before anything
else is built on it: see [Planned: collections and partition keys](#planned-collections-and-partition-keys).
Everything else here is proposed. Written 2026-12-26, last changed 2026-12-28.

## Goal

Rewrite StaticDB in Rust as a distributed key-value store that grows by adding SSDs to
a machine and machines to a cluster. A value is a block of bytes, stored exactly as sent,
with a data type. Most data will come in and go out over HTTP. It keeps its simple
query language, and it still works on one machine as a library, from a shell and from Python.

Six promises:

- **Safe commits.** A commit is saved completely or not at all, also if its keys are on several
  SSDs. After a crash, no confirmed commit is missing.
- **No fixed size.** Data is split into shards. A shard that grows too big is split
  again, and shards can move to new SSDs and machines.
- **Streaming.** Values are read and written in small pieces, so a value never has to
  fit in memory.
- **Bounded space.** Each SSD gets a size limit that is never passed. Freed space is
  reused before any more is taken.
- **Contained failures.** A dead SSD affects only the shards on it. Once
  replication exists, those shards are rebuilt from copies on other machines.
- **Correct before available.** If something is missing or in doubt, the answer is an error, never
  a wrong, old or incomplete value.

Not in the first version:

- Opening database files made by the C++ version.
- Looking inside values. Programs that store JSON read and check it themselves.
- Reading keys in sorted order.
- Encryption of stored data.
- Several programs opening the same folders at once. They will share a database
  through the server instead.

## Terms

| Term | Meaning |
|---|---|
| Machine | One running StaticDB process with one or more SSDs |
| Store | One data folder on one SSD, with its own engine and WAL |
| Shard | A range of key hashes. It lives entirely in one store |
| Joint commit | A commit with keys in several stores. Each store saves its part |
| Copy | The same shard held by another machine, for safety |
| WAL | Write-ahead log: every change is written here first |
| Page file | One file per store that holds all of its data |
| Slot | A 64 KiB piece of the page file. It is either free or belongs to one owner |
| Block | 4 KiB, a sixteenth of a slot. The smallest piece that is read and checked |
| Object | A key's value together with its data type, size and place on disk |
| Sorted table | Keys and values in order, stored in slots, never changed once written |
| Large value | A value over 256 KiB, stored in its own slots |
| Data type | What a value is. Every value has one: `block` for plain bytes, or a label such as `application/json` or `image/png` |
| Memory table | The newest changes, sorted in memory. When it is full, it is saved as a sorted table |
| Manifest | The list of a store's sorted tables, shards and slots in use |

## Overview

```
Machine
├── Store 1 on SSD 1: engine + WAL → its shards
├── Store 2 on SSD 2: engine + WAL → its shards
└── Store 3 on SSD 3: engine + WAL → its shards
```

| Decision | Reason | Cost |
|---|---|---|
| Values are plain bytes | Any data can be stored, and nothing has to be parsed or checked | The database cannot return part of a value by name, or notice bad JSON |
| Whole shards on one SSD | SSDs work in parallel, and one failure stays contained | One shard is never faster than one SSD |
| One engine and WAL per SSD, shared by its shards | One flush can save commits from many shards | Moving a shard means copying a range of keys, not a folder |
| LSM engine: WAL, then memory, then sorted tables | Keys do not have to fit in memory, and writes are sequential | Data is rewritten in the background, and a read may check several tables |
| All data in one page file of 64 KiB slots | Any free slot fits any data, so space is always reusable and one size limit covers everything | We track free slots ourselves, and a mistake there would corrupt data |
| 4 KiB blocks | A small object costs one 4 KiB read. With 16 or more reads at once, the test machine did about twice as many per second as with 16 KiB blocks, for slightly less CPU per read | Slightly more space than 16 KiB blocks, about 0.5%, and later compression would save less |
| Large values in their own slots | They can be streamed, and compaction does not rewrite them | Up to one slot is partly empty per value |
| Shards are ranges of a key's hash | Keys spread evenly, and a shard can be split without rewriting data | Listing keys has to ask every shard |
| A commit over several SSDs is all or nothing | No half-saved commits, ever | It is as slow as the slowest SSD in it |
| Tokio for waiting, ordinary threads for disk work | Thousands of requests can wait without a thread each, and a slow SSD does not hold up the others | A read from disk has to pass between threads |

CockroachDB also gives each store its own LSM engine and never puts two copies of
the same data on one machine
([storage layer](https://www.cockroachlabs.com/docs/stable/architecture/storage-layer)).

## Planned: collections and partition keys

Decided on 2026-12-27. The first seven steps are built, the rest is not, see
[Order of work](#order-of-work). The goal is the simplest logic that is still safe, with
little CPU and memory. Where this section says something else than the ones below it, this one is the plan
and the others describe the code as it is now.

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
- The same partition key means the same SSD, in all collections.

**One commit, one partition key.** A commit can change many objects in many collections, but all of
them have the same partition key. It is therefore always on one SSD and takes one flush there. All or
nothing across SSDs, as it is built now, is given up for this. A program that changes two partition
keys makes two commits, and after a crash it can find only the first one.

### Layers

| Layer | Its job | Does not know |
|---|---|---|
| API | Turns structs into bytes and back | Where anything is |
| Store | Finds out which disk has a key, from its partition key. Has the list of collections, and moves partitions | Files, WAL, tables, slots |
| Disk, one per SSD | Saves and finds the bytes of a key, and survives crashes. Everything on its SSD is its own business | Structs, collections, partition keys, other disks |

These names differ from the rest of this document: what is called "store" there is a disk here. The
crates have the new names already, but in the code, the type for one disk is still called `Store`.

The disk deals only in bytes. It is given a key, and it answers with the value or with "I do not have
this key":

```rust
disk.save(changes).await?;                               // all or nothing, safe when it returns
let value = disk.get(key).await?;                        // the bytes, or None
let stream = disk.get_stream(key).await?;                // the same, piece by piece
let large = disk.upload(key, input).await?;              // written now, saved with `save`
```

Which bytes belong to a key, in which slots they are and how the WAL is used cannot be seen from
outside. Only what moves a partition is added to this, see below.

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
| `staticdb-store` | Finds the disk for each key, and moves data |
| `staticdb-disk` | Everything on one SSD |
| `staticdb-files` | Log and Pages. The disk uses it, and the store for its few files, such as `STORE` |
| `staticdb-bitmap` | The map of free slots. Finds, takes and frees numbers, and knows nothing about files. Only Pages uses it |
| `staticdb-types` | Keys, objects and errors |

All of them exist. `staticdb-joint` goes away with joint commits.

The WAL and the manifest stay modules of the disk. Only the disk uses them, and they describe its own
tables.

### Which disk

This takes two steps, and each has a trait of its own, so that other strategies can be added:

```rust
/// Which partition a key is in. It has to give the same answer every time.
trait Partitioner {
    fn partition(&self, partition_key: &[u8]) -> Partition;
}

/// Which disk gets a partition. It is asked when partitions are given out or moved.
trait Placement {
    fn place(&self, partition: Partition, disks: &[DiskStatus]) -> DiskId;
}
```

| Trait | First version | Possible later |
|---|---|---|
| `Partitioner` | Hash: the first 16 bits of SipHash with the database's secret | Ranges of keys |
| `Placement` | By room: each disk gets as many partitions as fit its share of all limits | Round robin, rendezvous hashing |

**The partition** is a number from 0 to 65,535. It has to be calculated the same way for ever, because
otherwise a key could not be found again. The strategy is therefore chosen when the database is
created, and its name is saved in the `STORE` file. The number of partitions can be raised later by
splitting each one into equal parts.

**The disk** of each partition is in a table in memory, which takes 128 KB. Reads and commits only look
there and never ask the strategy. So this strategy can be changed at any time, and even one that does
not give the same answer twice is safe, such as round robin. It could not be used for keys: nobody
would know later where a key went.

Finding the disk costs one hash and one lookup.

Each disk writes down only which partitions it has. The store puts the table together when the
database opens. Every partition has to be on exactly one disk.

### Moving a partition

From disk A to disk B, with one moment that decides. The disks can do this already. The store uses it
from step 9 on, and until then it moves ranges as described under [Several SSDs](#several-ssds).

Some partitions move together, as one move with a number that is never used twice. Each disk only
does its own part, and saves it as a note in its WAL, in the order of its commits. Whoever moves the
partitions calls these one after another:

```rust
let mut transfer = Transfer::between(&a, &b)?;
transfer.prepare_partitions(partitions)?;                       // 1. large values, all stays in use
let moving = a.close_partitions(number, partitions).await?;     // 2. A refuses changes from here on
let copy = transfer.copy_closed(&moving)?;                      // 3. the rest, then a flush
b.save_copy(copy).await?;                                       // 4. B: "the copy is complete"
a.give_partitions(&moving, b.number()).await?;                  // 5. A: "given to B". This decides
b.own_copy(number).await?;                                      // 6. B: "they are mine"
// ... the store changes its table, and waits until nobody uses the old one ...
a.release_partitions(number).await?;                            // 7. A: "released"

b.drop_copy(number).await?;                                     // instead of 5, together with
a.open_partitions(number).await?;                               // this one, to give the move up
```

1. **Large values** are copied first, while everything stays in use.
2. **A closes the partitions.** This has its place in the order of all commits. Once it answers,
   everything from before is saved and visible, and later changes are refused. It is only in memory:
   after a crash, A can change them again. The answer has the number of A's last commit.
3. **The rest is copied:** the small objects, also those that only A's memory has so far, and the large
   values that came meanwhile. Every object keeps its commit number, because that is its
   [version](#two-saves-at-the-same-time).
4. **B notes that the copy is complete,** with A's last commit number. Nobody can read it, merging does
   not touch it, and it stays after a restart. It is never mixed with anything else, so if it is
   dropped, its room is free at once.
5. **A notes that it has given the partitions to B.** This one flush decides it. A never changes them
   again, but still reads them, because reads can still use the store's old table.
6. **B notes that they are its own.** The copy becomes one of its tables, and it takes changes to them.
   Its commit numbers go on above both A's last one and its own. This is a flush of its own. It could
   share the one of the first change, but that would be more to go wrong for one flush less.
7. **A notes that they are released,** once nobody reads them there any more. From here on, its data is
   old and is cleaned up. A disk takes a partition back only when nothing of its old data is left.

**After a crash or a failed flush,** the store asks all disks what they have, and goes on from there:

| A | B | Then |
|---|---|---|
| Has not given them away with this number | Has a copy | B drops the copy |
| Has given them to B with this number | Has the copy with this number | B owns it, and after that A releases them |
| Has given them to B | Has no copy any more | B has owned it. A releases them, if B or a disk that got them later has them |
| Is missing | Has a copy | Nobody can tell. It stays, and these partitions give an error until A is back |
| Has given them to B | Is missing | The same, until B is back |

A disk with a failed flush does not know what is on its SSD. It counts as missing here until it was
opened again. The function for this table is `unfinished_moves` in `staticdb-disk`. It only gives what
is safe to do right now, and is asked again after each round, so another crash in between changes
nothing. So far only tests use it.

**If something fails without a crash:**

- Before step 5, or if step 5 was certainly not saved, the move is given up. A can be changed again, and
  B drops the copy.
- If the flush in step 5 fails, nobody can tell whether the note is on the SSD. A stops, as after any
  failed flush, but the partitions are still read from it. Neither A nor B deletes anything until both
  were opened again.
- If the flush in step 6 fails, B stops in the same way. A keeps its note and its data.
- A step that makes no sense gives an error and changes nothing: giving what is not closed, owning a
  copy that is not there, a copy of what the disk has or still has old data of, or a number that is
  used already.
- A copy can be made right before a collection is deleted, and arrive after B has said that it has nothing
  of it. B refuses it, because its objects would stay for ever. The move is given up and tried again.
  See [Clearing out](#clearing-out-what-is-not-needed).
- A copy that does not fit gives an error, and nothing is left of it. Even a disk that is too full to
  save its memory can still note that a copy is dropped.

**Numbers.** Commit numbers of two disks meet in B's tables. That is safe because all numbers in the copy
are at most A's last one, and everything that B does with these keys after step 6 is above it. So the
newest version of a key is still the one with the highest number, and no version comes twice for a key,
also after many moves. Objects of different keys can have the same number.

The store looks at its table again at the moment when a commit gets into the queue of a disk, because
the partition may have moved while the commit was waiting. If it still comes too late, the disk refuses
it.

A read keeps the table that it started with, and A deletes nothing while a read still uses the old
one. So a disk never has to answer that a key is somewhere else. Nothing moves while an SSD is missing.
Small partitions move many at a time, in one step.

**Changes wait for a moment,** from step 2 until step 6. Reads and the changes to all other partitions go
on. A step should take no more than about 64 MiB of small objects, so that the wait stays short. Only a
single partition with more than that takes longer. Following every change during the copy would avoid
the wait, but it is more code, with more that can go wrong.

On the test machine, both disks on the same SSD, with objects of 100 bytes, each measured three times:

| Small objects | Partitions next to each other | Changes wait | Partitions far apart | Changes wait |
|---|---|---|---|---|
| 1 MiB | 512 | 16 ms | 512 | 80 ms |
| 16 MiB | 8,192 | 41 to 43 ms | 8,192 | 1.1 s |
| 64 MiB | 32,768 | 116 to 133 ms | | |

About 12 ms of that are the three flushes of steps 4 to 6. Partitions that are not next to each other
are read one by one, which takes about 0.1 ms for each. With thousands of them, noting a move also gets
slow, and all reads of A waited for up to 0.18 s in step 7. So it is better to move neighbours.

### Full, dead and missing SSDs

**Full.** It is the store's job that no disk gets full. It moves partitions from fuller disks to
emptier ones early enough, and each disk frees the space of replaced and deleted objects by merging.
Objects that are still in use are never deleted to make room. If a disk is full all the same, a write
to it gives an error for now.

**Dead.** Copies on other machines will cover a dead SSD, once that layer is built. Until then, its
data is lost. There will be no second copy on another SSD of the same machine.

**Missing at the start.** The database does not open and names the SSD, as today. So a loose cable is
noticed at once. A program can ask to open without that SSD:

- Everything in the partitions on it gives the error `Unavailable`, never "not found", because the data
  may still be there. All other partitions work as usual.
- Until it is back, nothing moves, and no collection is created or deleted.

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
- **A range that was given away** leaves the cache before the disk notes that none of its data is left.
  It cannot come back earlier. So nothing has to be done while it is given or taken, when all reads
  have to wait.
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
let (order, version) = orders.get_with_version("user1", "order-17").await?;
// ... change the order ...
orders.replace(&order, version).await?;   // error `Changed` if somebody saved it since
```

**So far, only a disk can do this.** Programs get it after step 9. Until then, an object that moves gets
another commit number on its new disk, so a check could pass although the object has changed. Between
the store and a disk, it looks like this:

```rust
let found = disk.get_with_version(key).await?;       // the object and its version, also as a stream
let mut checks = Checks::new();
checks.add(key, Some(version))?;                     // or `None`: there must be no object
let version = disk.save_if(changes, checks).await?;  // the new version of all that it changed
```

- After `Changed`, the program reads the object again, makes its change again, and saves it again.
- **If the answer never arrives,** for example after a timeout, the save may still have worked. Trying it
  again then gives `Changed` because of the program's own save. So it has to look first whether its
  change is there already, or it makes it twice.
- **The version is the number of the commit** that saved the object last. Tables and the cache have it
  for every object already, so this takes no more room.
- The same check can ask that an object does not exist yet. A deleted object counts as one that does
  not exist.
- A commit can check several objects of its partition key. If one check fails, nothing is saved. The
  checks of one commit can take 1 MiB, which is enough for 17,000 keys of 20 bytes.
- The disk checks right before it writes the commit to the WAL, in the order of the commits. A commit
  also sees the ones that are flushed together with it. If that flush fails, all of them fail. A commit
  whose check fails takes no commit number, because a gap in the WAL's numbers looks like damage.
- **The check itself never waits for the SSD,** because all other commits would wait with it. It takes
  two steps:
  1. Before the commit gets into the queue, its versions are looked up. The last commit that could be
     seen at that moment is noted.
  2. When it is its turn, the writer looks for a newer change to these keys: in the same group, among
     the commits that nobody can see yet, and in the memory tables. If there is none, what was looked
     up is still true, unless a commit from after the lookup is in a sorted table by now. Then nobody
     can tell, and the versions are looked up again, without the program noticing. That is rare,
     because a whole memory table has to be saved in between.
- **`Changed` comes only when the newer version can be read.** Otherwise the program would read the old
  one again, and fail again.
- **Joint commits,** until they are gone: a commit with checks is never a part of one. If the last change
  to a key is a joint commit that is not decided yet, the check fails. Reading again does no harm.
- When a [partition moves](#moving-a-partition), its objects keep their versions, and the new disk goes
  on with higher commit numbers than both disks had. So the same key never gets the same version twice.
  The store moves partitions in this way from step 9 on.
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

Its files stay as they are: WAL, manifest, and `pages.dat` with its sorted tables and slots. Objects stay
sorted by hash. With the first `Partitioner`, the partition is the first 16 bits of that hash, so the
data of each partition is next to each other in every table already. The disk is told the partition
with each request and does not know how it was chosen. Only another `Partitioner` would need tables
that are sorted by partition first and note where each one starts.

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

**The list of collections** is on every SSD, in a file of its own called `COLLECTIONS`. Each change is
added to its end, so that creating one collection does not write 100,000 others again. A new collection
can be used once it is on every SSD. When the database opens, it puts the lists of all SSDs together: a
collection that is on one of them exists, unless one of them says that it was deleted.

### Deleting a collection

A deleted collection is gone at once, and its space is freed later:

```rust
db.delete_collection("orders").await?;   // takes no longer with ten million objects than with ten
```

1. The store accepts no new writes to the collection and waits for the commits to it that have already
   begun. Then it writes "closing" into the list of collections on every SSD, with a flush.
2. It writes "deleted" into the list on every SSD, with a flush. Then the call returns. From here on,
   there is no such collection, for reads and for writes.
3. In the background, each disk [clears out](#clearing-out-what-is-not-needed) the objects. The disks can
   do this already.
4. Once all disks say that nothing of it can be left, the entry is taken off the list.

- **After a crash or a failed flush,** this is settled when the database opens. The collection is deleted
  if one SSD says so, and the others are told. If all SSDs are there and none says so, it is in use
  again as if nothing had happened.
- **Why two rounds.** Say only one SSD got "deleted" before a power cut, and the database is then opened
  without it. If the others knew nothing, they would accept new orders, and those would be gone when
  that SSD is back. With "closing", they know. The collection can then be read but not written until
  all SSDs are there.
- **Its number is never used again.** A new collection called `orders` gets a new number and starts
  empty, even while the old objects are still being removed.
- **The disk still does not know collections.** The store gives it a function that says for a key
  whether its object is still needed.
- Streams that are being read at that moment can finish.
- This is not possible while an SSD is missing, because its list could not be changed.
- It cannot be undone. The space is not free right away, and until then it counts as used.

### Clearing out what is not needed

The disk is told what is still needed, and says how far it is:

```rust
/// Says for the bytes of a key whether its object is still needed.
type IsNeeded = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

disk.clear_out(number, is_needed);     // starts it, and does not wait for it
let number = disk.cleared();           // nothing that was not needed at this number can be left here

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
| Copies of partitions | Leave it out. If the two disks have different numbers, the higher one counts |
| Cache | Nothing is done. Nobody asks for these objects, so they go when there is no more room |

So deleting ten objects does not write the whole SSD again. What is left in a table goes when the table
is merged anyway, or with `compact`. Until then, `cleared` stays where it is.

**Why `cleared` never says too much.** Each table has two marks in the manifest: up to which number it has
nothing unneeded, and up to which number it was read. The first one is raised only if the function of
that number was asked for all keys of the table, and in the same change of the manifest that makes it
true. `cleared` is the lowest first mark of everything that can have objects:

- tables of all levels, also those with data that was given away but is not gone yet, and those that came
  with a move and are not in the manifest yet
- memory tables. They have a mark too: the number at which they were started, because no commit from
  after that can have anything unneeded. What is read back from the WAL is asked for when the disk opens
- copies from other disks that nobody uses yet. They keep the mark that they were made with

A disk refuses a copy with a mark below its own number. Without that, objects could arrive after all disks
have said that they have none, and would then stay for ever. The thread that makes the commits also
changes the number, so nothing can come in between. After a failed flush, `cleared` is 0 until the disk
is opened again, because a commit can be on the SSD that nobody knows of.

**What can hold it back for long:** a table with less than a tenth to clear, a damaged one, or a copy of a
move that was not finished.

- **If the function panics,** the objects stay, and the table keeps its first mark. It is tried again with
  the next number and after the next opening. All other tables are cleared.
- **If there is no room** to write a table again, the others come first. They can make some.
- **After a restart,** only tables that were not read for this number yet are read.
- **If there is always something to merge,** one step in eight still reads a table, and one in eight writes
  a table again without what was given away. A full disk leaves the second one out, because it has to make
  as much room as it can first.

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
- **Copies.** A commit that copies a large value to another SSD needs one buffer from the pool. At that
  point, it holds nothing that a stream waits for. The mover has a buffer of its own, because commits
  wait for the mover, and it must not wait for a slow client.
- **Slow clients** keep their buffers as long as they are connected. The HTTP server has to end streams
  that stand still, or a few hundred of them could make all others wait.
- **Passing a download on to an upload** takes four buffers. If all buffers belong to tasks that do
  this and have only two yet, they wait for each other for ever. The server must not do this without
  a limit of its own.

Everywhere in the code, a `Vec` is made with its capacity if the size is known or can be estimated.

### Structs instead of data types

This is only how it looks from outside, so it comes after the rest. A program saves a struct and gets
a struct back:

```rust
#[derive(Serialize, Deserialize, Record)]
struct Order {
    #[partition_key]
    user: String,
    #[key]
    id: String,
    price: u32,
}

let orders = db.collection::<Order>("orders").await?;
orders.put(&order).await?;
let order: Option<Order> = orders.get("user1", "order-17").await?;
```

The API turns it into MessagePack, with the names of the fields. Other languages can read that, and
fields with a default can be added later. The names cost some bytes in every object. Data types go
away. Photos and other files get collections of plain bytes, which are streamed as today.

### What goes away

- Joint commits, with `Ticket` and the crate `staticdb-joint`.
- Shards as ranges of any size, `Give` and `Take`, and the answer that a key is elsewhere.
- Key groups with `{braces}`. The partition key does the same in the open.
- Data types, once structs are there.

Each step that changes the files gives them a new format version, and older stores cannot be opened.

### Order of work

From the bottom up. Nothing is built on a layer before that layer is complete and tested on its own.

**The lowest layer**

1. **Done.** The crates have their new names, and `staticdb` is split into the API and the store. Files
   only moved.
2. **Done.** The map of free slots has a crate of its own, Pages gives out places, and the log has
   crash tests of its own. Files have format version 3.

**The disk.** The store goes on using it as today, so what only the old store needs stays until step 9.

3. **Done.** Keys are bytes instead of text.
4. **Done.** The memory as a cache with a size limit, instead of only the newest objects.
5. **Done.** The pool of buffers for streams, and a flush every 64 MiB during an upload.
6. **Done.** Checking versions, inside a disk. The store can offer it only after step 9, because only the
   new way of moving keeps the versions of objects.
7. **Done.** What a disk has to do when a partition moves or a collection is deleted, in two parts:
   - **Done.** Copy it out and in, give it away, own it and drop it. With crash tests: a crash and a
     failed flush at every step. Files have format version 4.
   - **Done.** Clear out what is not needed, asking for each key. What was given away is cleaned as
     before. Files have format version 5.

**The store and the API**

8. Collections and addresses of three parts, the table of partitions instead of ranges, and one partition
   key for each commit. A partition is a range of hashes, so the mover of today can go on moving whole
   partitions until step 9.
9. The new way of moving, with the calls from step 7. Then joint commits, `Give`, `Take` and ranges of any
   size are removed.
10. Deleting a collection.
11. Structs.

Each step ends with all tests passing.

Queries come later. A query over a whole collection can then ask all SSDs at the same time.

### Still open

A review on 2026-12-27 left these to be decided:

- **Very large partition keys.** Moving 50 GB of small objects stops their writes for about a minute, and
  their index takes about 1 GB, because it has a whole key for each block. `DiskStatus` has to say how
  large each partition is.
- **One limit for all memory.** The limits are for each disk today. `get` also reads a large value whole,
  the queue of commits is limited by number and not by size, and each large value takes about 150
  bytes of memory.

## Shards

**Which shard a key belongs to.** Each key is hashed to a 64-bit number, and each
shard is a range of those numbers. The hash is SipHash-2-4 with a random secret
made when the database is created, so nobody can craft keys that all land on one
shard. The hash can never change for an existing database.

**Key groups.** If a key contains `{name}`, only what is inside the first pair of
braces is hashed. `{user1}profile` and `{user1}orders` therefore always share a
shard. If the braces are empty or never closed, the whole key is hashed as usual.

**How keys are stored.** Inside the engine, objects are sorted by their key's 8-byte hash and
then by the key itself. Each shard is then one unbroken range of the engine's data. The hash is not
saved with each object, because it can be calculated again from the key.

**How many.** As few as possible. On one machine, a shard is simply a range of hashes that is on one
SSD. A new database has one per SSD, as wide as the SSD's share of all size limits. More appear when
data moves, and neighbours on the same SSD become one again. Shards have no numbers and no largest
size yet. Both come with several machines, where whole shards are copied to other machines.

## Several SSDs

The database is opened with a list of folders, one per SSD, each with a size limit. Two
folders on the same SSD work but gain nothing.

```
E:\staticdb\
├── STORE              which database and store this is
├── LOCK               stops a second program from opening the store
├── MANIFEST           which sorted tables and shards it has, and where reading the WAL starts
├── wal\000012.wal     recent changes
└── pages.dat          all data, in 64 KiB slots
```

`STORE` holds the database ID, this store's number, the hash secret and a numbered
list of all stores. If the lists differ after a crash, the one with the highest version
wins.

**Who has which shard.** Each store knows its own ranges and checks every read and write against
them. The database keeps a map of all stores in memory, only to find the right one quickly. When it
opens, the ranges of all stores together have to cover every hash exactly once.

**Moving data between SSDs** goes in small steps of about 64 MiB. Each step moves one range of hashes:

1. Large values in the range are copied to the new store while everything stays in use.
2. New writes to the range wait. Reads go on, and so do writes to all other keys.
3. The range is read from the old store and written to the new one as one finished sorted table. The
   new store flushes it.
4. A joint commit hands the range over. The old store's part says that it gives the range away, and
   the new store's part says that it takes it, with this table and these large values.
5. Writes go on in the new store.

A joint commit is all or nothing, so each key has exactly one owner at every moment, also after a
crash at any point. Until then, nothing refers to the copy, so after a crash its slots are simply
free.

All keys of a group have the same hash and have to move in one step. Writes to a very large group
therefore wait longer.

**Cleaning up.** Whatever a store has outside its own ranges is dead data. Sorted tables that are
completely outside are dropped at once, and merging leaves dead data out. Other tables that can have
some are written again without it once the move is over, or earlier if the store is full. The
manifest lists the ranges that were given away until none of their data is left. A store does not
take a range again before that, so old values can never come back. A damaged table stays as it is,
unless it is completely outside. The ranges that it can have data from then stay on the list.

**When data moves.** The fill level of a store is the space it uses, as a share of its limit. If the
levels of two SSDs are more than 5 points apart, data moves from the fuller to the emptier one until
they are about equal. Every part of the hash range counts as if it had some data already, together
10% of all limits, so a new SSD gets its share of the keys even while there is little data. A store
never gets so much that it would reach its warning level. In between, the mover rests as long as it
has worked, so that it does not slow down everything else.

**Adding an SSD.** Open the database with the extra folder. The new store is made complete first, and
then every store lists it. Data then moves to it by itself.

**Removing an SSD.** `drain` moves everything to the others and then takes the store off the list.
Its folder can be deleted afterwards. If it is interrupted, call it again.

**A missing or damaged SSD.** Opening fails and names the store. The caller can choose to open
without it. Then:

- Keys in the missing ranges give an "unavailable" error, never "not found", and `$keys` fails
  instead of returning a partial list.
- Nothing moves, and no SSD can be added or removed.
- A joint commit from just before a crash can be in doubt, because only the missing SSD could tell
  whether it was complete. Its keys give an error, and the stores that have a part of it accept no
  commits until the missing one is back.

**Until replication exists, a dead SSD means its shards are lost.** The only
protection is a backup: close the database and copy all of its folders together.

## Commits

Changes wait in memory, in the session that made them, until `commit`. Only that
session sees them. If two sessions change the same key, the later commit wins.

**All or nothing, everywhere.** All of a commit's changes are saved together or not at all, whichever
SSDs they are on. Readers see all of them from the same moment on.

**On one SSD,** a commit is one entry in the WAL. One flush saves it, together with all others that
are waiting.

**On several SSDs,** it is a joint commit:

1. Each store writes its part to its WAL and flushes. All of them do so at the same time. Every part
   says which stores have the others.
2. **The commit counts once every store has its part, and no store has given it up.** There is no
   further mark to write, so it takes one round of flushes, like any other commit.
3. Readers see it on all stores at once, and the caller gets the answer.
4. With its next group, or after a tenth of a second without one, each store notes that the
   commit is settled. After that, it no longer has to ask the others about it.

**When a part fails:**

| What happened to the parts | Result |
|---|---|
| One was certainly not saved | The commit is given up. It can never count, because a part is missing |
| A flush failed, so nobody knows whether that part is saved | A store that has its part writes down that the commit is given up, and flushes. Only then is the caller told that nothing was saved |
| That cannot be written either | The result is unknown until the database is opened again. The stores that have a part stop |

**After a crash,** the stores compare what they have before the database opens. If every store has its
part, the commit counts. If one never got it or has given it up, it is dropped everywhere. If a store
says that a commit was settled and another one has lost its part, that is damage, and the database
does not open.

**Order.** The commits of one store become visible in the order of its WAL. A later commit therefore
waits for a joint commit before it, until that is settled. Joint commits are put into the queues of
all their stores in the same order, so two of them can never wait for each other. The cost is that a
slow SSD holds up others, as far as they have commits together.

An HTTP upload of one value is one key, so it never needs a joint commit.

## Streaming

The engine does all of this for one store. The HTTP parts come with the server.

**Uploads are streamed in, but saved only at the end.** A client can disconnect halfway,
so nothing is visible until the last byte has arrived. Until then, readers see the old value.

1. The key, login and declared size are checked before the body is read. The key gives
   the shard, and so the SSD. If the size is known
   and the value is large, its slots are reserved now, so an upload that cannot fit is refused at once.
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

A body is never streamed straight into the WAL. All shards on an SSD share one WAL, so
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
key → shard → store → object → bytes, or large value → slots → bytes
```

| Value | Where its bytes are |
|---|---|
| Small, under about 4 KiB | In a block shared with other objects. About 32 objects of 100 bytes fit in one |
| Medium, up to 256 KiB | Next to the key as well, across several blocks in a row |
| Large, over 256 KiB | In slots of its own, as many as it needs. Next to the key are only its owner number and size |

As a sketch:

```rust
struct Object {
    data_type: DataType,
    size: u64,
    data: Data,
}

enum DataType {
    Block,            // plain bytes
    Label(String),    // "image/png", "application/json", ...
}

enum Data {
    Inline(Vec<u8>),    // up to 256 KiB
    Large(OwnerId),     // larger
}

struct Place { owner: OwnerId, size: u64, slots: Vec<Run> }
struct Run { first: u32, count: u32 }
```

For example, a 10 MiB video needs 161 slots:

```
"video1" → video/mp4, 10,485,760 bytes, large value 77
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
Without one, the limit is 80% of the SSD's size. It covers everything the store writes: page
file, WAL and manifest. The space is not taken up front.

| Used, as a share of the limit | What happens |
|---|---|
| Below 80% | Normal |
| 80%, warning | Metrics show a warning. Later, shards start moving to SSDs with more room |
| 90%, full | New and replaced values are refused. Reads, deletes, compaction and moving shards away still work |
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

**Only the full SSD refuses.** Keys on other SSDs can still be written. From step 6 on, the
error says which store is full.

**Other programs** can fill the SSD as well. The store looks at the real free space whenever it has
written a table, and before each upload. It counts as full while less than the reserve is left,
free slots included. Space the file has already grown into is safe: growing a file reserves the
space at once, on Linux with `fallocate`.

**Changing the limit.** It can be raised at any time. If it is lowered below what is
used, the store counts as full until enough is deleted or moved away. Until then,
its files may take up to 1 GiB more than what is in use, because not even deletes could be saved
without some room. That gets less as space is freed.

**Metrics**, per store: limit, used and free space, warning and full state, refused writes, large
values, tables that wait to be merged, how often commits were saved and how long that took, and
later the number and size of shards.

## Inside a store

**Write.** One writer per store:

1. Collects the commits that are waiting into one group of up to 64 MiB.
2. Checks those that say [which versions](#two-saves-at-the-same-time) they are based on, and gives each
   commit that is saved the store's next commit number.
3. Appends the group to the WAL and flushes once.
4. Puts the changes in the memory table and answers the callers, in order. A joint commit first has
   to be saved by its other stores too, and whatever comes after it waits for that.

The next group is not written until the flush has finished. Recovery relies on this.

**Memory table to sorted table.** A memory table is full when it takes 128 MiB of memory. A new
one and a new WAL file are then started, and the full one is saved like this:

1. It is written to free slots as a sorted table, and the page file is flushed.
2. The manifest records the new table, the last commit number in it, which keys got or lost a large
   value, what changed about ranges and joint commits, and that reading the WAL now starts with the
   next file. That is one change with one flush.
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

Each read uses a snapshot: the ranges and tables in use and the store's last visible commit when the read
started. Newer changes are ignored, so a read never sees half a commit, and it never waits for a
flush. There is one exception: if a large value is replaced while a read is still looking for
it, the read looks again and gives the newer value. A read holds on to its tables until it ends,
so a sorted table needs only the newest change to each key.

**Memory for finding objects.** With many small objects, this matters more than disk space:

- The index holds about 8 bytes for each block: the hash of the first object that starts there.
  Where neighbouring blocks have the same hash, as in a large key group, it holds the key too.
- Tables on the deepest level have no filter. That level holds about 90% of all objects, and a
  read that gets that far usually finds its key there. The cost is one disk read for most keys
  that do not exist.
- Indexes and filters stay in memory up to a limit of 512 MiB per store. Beyond that,
  the parts used least are dropped and read from the SSD again when needed.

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
key that is looked up in the table if its index or filter is damaged. Compaction leaves that
table alone instead of dropping its keys.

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
- **Turns.** Reading a table to [clear it out](#clearing-out-what-is-not-needed) and writing one again
  without what was given away come last. But each of the two gets one step in eight, even if there is
  always something to merge.
- **Falling behind.** With more than 8 new tables, commits are slowed down, more with each table.
  With 20, saving memory tables waits, and commits wait with it.
- **Failures.** A step that fails changes nothing and is tried again later. A table with a
  damaged block is left as it is, and merging goes on around it. New tables then go to the level
  above it. If the damaged table is itself a new one, everything newer stays above it, so old
  values can take up to as much space again.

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
| 8 | 2 | Format version, `5`. Stores with an older one cannot be opened |
| 10 | 1 | File kind: `1` WAL, `2` manifest, `3` page file, `4` store |
| 11 | 1 | Reserved, `0` |
| 12 | 4 | Flags, `0` for now, kept for later features such as encryption |
| 16 | 8 | Number of the WAL file, `0` for the others |
| 24 | 8 | Marker: random for each WAL and manifest file, `0` for the others |
| 32 | 4 | Store number |
| 36 | 4 | Checksum of the 36 bytes before it |

A file with an unknown version or flag, or the wrong number for its name or store, is refused.
From step 7 on, a file starting with the old `staticDB V1.0` signature gets a clear "old format"
error. Until then, it counts as damaged. New files are written under a temporary name, flushed
and then renamed.

Owner numbers have 64 bits. Each time a store is opened, they start at a random place, so none is
ever used twice in practice, also after a crash, and nothing has to be saved to make sure of it.

### Store file

After the header, `STORE` holds:

| Offset | Size | Field |
|---|---|---|
| 0 | 16 | Database ID, random |
| 16 | 16 | Hash secret, random |
| 32 | 8 | Version of the list of stores. `0` means that the database is still being made |
| 40 | 4 | Number for the next store that is added. No number is used twice |
| 44 | 4 | Number of stores |
| 48 | | For each store its number (4) and a random ID (16) |
| | 4 | Checksum of everything after the header |

A new store writes `STORE` after its other files. A store that has a `STORE` file is therefore
complete, and one without it starts over, unless its WAL shows that there were commits. That is
damage.

A new database with several stores first makes all of them with version `0`, and then writes every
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

Each entry is one commit, or a note about joint commits:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | Commit number within the store, up by one each time. `0` for a note about joint commits |
| 8 | 1 | Kind |
| 9 | 3 | Reserved, `0` |
| 12 | 4 | Length of the rest |
| 16 | | The rest, depending on the kind |

| Kind | The rest |
|---|---|
| `1` Commit | Changes |
| `2` Part of a joint commit | Its joint number (16), number of stores (4), their numbers (4 each), changes |
| `3` Settled | A joint number (16): all parts in this store up to it are settled. Then the joint numbers (16 each) of those that were given up |

A joint number is the number of the opening (8) and a counter (8) that starts again each time the
database is opened. Every opening has a higher number than the ones before, so no joint number is
used twice. Parts are in the order of their joint numbers in every WAL.

A part that was given up keeps its commit number, but its changes do not count. A store also notes
those that it was asked to save but never wrote. Otherwise its next note would count them as saved.

And each change:

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | Kind: `1` Put, `2` Delete, `3` Put large, `4` Give, `5` Take, and `6` to `10` for moving partitions |
| 1 | 1 | Data type length. `0` means `block`. Always `0` for Delete |
| 2 | 2 | Key length |
| 4 | 4 | Value length, `0` for Delete |
| 8 | | Key, then the data type, then the value |

For Put, the value is the bytes as sent, and it can be empty. For Put large, it says where the
bytes are:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | Owner number |
| 8 | 8 | Length of the value |
| 16 | | Slot ranges in order, each a first slot (4) and a count (4) |

A commit holds each key at most once, with its last value. Which slots it frees is not written
down, because it follows from the commits before it.

Give and Take have no key and no data type. They are only in joint commits that move a range of
hashes to another store. For Give, the value is the first and the last hash (8 each). For Take:

| Offset | Size | Field |
|---|---|---|
| 0 | 16 | First and last hash |
| 16 | | The copied objects |

The copied objects are written like this, here and in the manifest:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | Length of the next field, `0` if there is no table |
| 4 | | The sorted table with the objects, as in the manifest |
| | | For each large value its length here (4), then the same as in the manifest |

**When [partitions move](#moving-a-partition),** each step is a commit of its own with nothing else in it.
It has no key and no data type, and is never a part of a joint commit. Its value is:

| Kind | Meaning | Value |
|---|---|---|
| `6` | A copy is complete | Number of the move (16), number of the old store (4), last commit number of that store (8), ranges, the copied objects |
| `7` | Given to another store | Number of the move (16), number of the new store (4), ranges |
| `8` | A copy is the store's own | Number of the move (16), last commit number of the old store (8) |
| `9` | A copy is dropped | Number of the move (16) |
| `10` | Released | Number of the move (16) |

The number of a move is that of the opening (8) and a counter (8). Ranges are their count (4), then the
first and the last hash of each (8 each).

Commit numbers have no gaps, with one exception. A commit of kind `8` has the number after the higher one
of the last commit before it and the last one of the old store. Any other gap is damage.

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

A table is a row of blocks: first the objects, then the index, data types and filter together,
and then one block for the footer.

**Objects** are sorted by hash, then by the bytes of the key. Each key is there once. They form
one long row of bytes, which is cut into blocks, so an object can continue into the next block. Each
of these blocks starts with 2 bytes: where in the block the first new object starts, counted from
byte 2, or `65535` if none does. For each object:

| Field | Size |
|---|---|
| Kind in the lowest 2 bits, `1` Put, `2` Delete, `3` Put large. Above it the number of the data type | 1 byte, or more from the 32nd data type of the table on |
| Key length | 1 to 3 bytes |
| Commit number, as the distance from the one in the footer | 1 byte or more |
| Value length, only for Put | 1 byte or more |
| Key, then value. For Put large, the owner number (8) and size (8) of the large value | |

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

**Data types** are saved once for each table, each as its length in 1 byte and its text. Objects
refer to them by number, starting at 1. `0` means `block`.

**The filter** is a Bloom filter with 10 bits for each key and 7 probes. It rules out more than
99% of the keys that are not in the table. An empty one means that there is no filter, as in the
deepest level. It uses the hash of the whole key, because all keys of a group have the same place
in the sort order.

**The footer:**

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | Flags, `0` for now, kept for compression |
| 4 | 4 | Number of blocks with objects |
| 8 | 8 | Length of the objects |
| 16 | 8 | The commit number from which the objects save the distance. None of them is lower |
| 24 | 4 | Length of the index |
| 28 | 4 | Length of the data types |
| 32 | 4 | Length of the filter |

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
| `1` Table added | Number of keys (4) and of deletes among them (4), lowest commit number (8), cleaned commit number (8), up to which number it is cleared (8) and was read (8), level (1), reserved (1), start, place |
| `2` Table removed | Owner number (8) |
| `3` WAL start | Number of the first WAL file that is still needed (8), number of its first group (8) |
| `4` Saved | Last commit number in sorted tables (8) |
| `5` Table start | Owner number (8), start |
| `6` Large value | Long hash of the key (16), its hash (8), place |
| `7` No large value | Long hash of the key (16) |
| `8` Ranges | Everything that the store knows about ranges, see below |
| `9` Opening | Number of the opening (8), the oldest one that can still have commits in doubt (8) |
| `10` Settled | A joint number (16). There is one for each opening |
| `11` Given up | A joint number (16) |
| `12` Copy | Number of the move (16), the copied objects as in the WAL |
| `13` Copy gone | Number of the move (16). The copy was dropped, or is among the tables now |
| `14` Table replaced | Owner number of the table before (8), then the same as for `1`. The new one takes its place, also in the order. If it is the same table, only its two last numbers are new |

The ranges are four lists, each with its count (4) in front:

| List | For each entry |
|---|---|
| Ranges that the store can read | First and last hash (8 each) |
| Ranges with old data, because they were given away | First and last hash (8 each), commit number of that (8) |
| Partitions that belong to another store but are not released yet. They are in the first list too | The same as in the WAL for kind `7` |
| Partitions of which the store has a complete copy that is not in use | The same as in the WAL for kind `6`, without the copied objects |

Each copy in the last list has one entry of kind `12`, and there is no other one.

A place is an owner number (8), a size in bytes (8), and its slots in order: first slot (4) and count
(4), for each row of slots next to each other. In the WAL, a large value is saved in the same way.

A start says from which point in the sort order on a table counts: the length of a key (2), a hash
(8) and the key. Without a key, it is before all keys with that hash. In a level, a table ends where
the next one starts, so a key is only needed where a large key group is split between two tables.

The deepest level is `1`. New tables have level `0`, and are listed from oldest to newest.

The long hash of a key is SipHash-2-4 with 128 bits and the store's secret. Large values are recorded
when their memory table is saved. Until then, they are only in the WAL. The same goes for ranges,
for tables and copies that came with them, and for the notes about joint commits.

The numbers up to which a table is cleared and was read are those of
[Clearing out](#clearing-out-what-is-not-needed). They are `0` as long as everything is needed.

A table is clean up to a commit number if it has nothing from ranges that were given away up to
then. A range that was given away stays listed until every table is clean up to that commit, or
cannot have anything from that range.

At every opening with all stores, all joint commits from before are settled first. What was noted
about older openings is then no longer needed.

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
| Key | 1 to 65,535 bytes of any kind |
| Data type | 1 to 255 characters of printable ASCII |
| Value | 0 bytes to 1 GiB. The upper limit is a setting, not part of the format |
| The part of a commit in one store | 64 MiB, keys included. A large value counts as its pointer |
| One store | The size limit it is given, from 4 GiB to 256 TiB |

A 1 GiB value will still have to be sent to every copy.

## Recovery

**Open.** All stores are opened at the same time. Each one reads its manifest, then replays its WAL from the file where the manifest
says to start. Startup time depends on the WAL and the number of large values, not on the size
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
along with the names of the files. If a program was killed before its flush, the operating
system can still show a commit that is not on the disk yet. Without this, readers could see that
commit, and a power cut could then take it away. Writing it again matters because Linux may not
repeat a flush that failed.

Joint commits that the WAL does not say are settled are held back, with everything after them. Once
all stores have read their WAL, they are settled as described under [Commits](#commits), and each
store notes that in its WAL before it accepts anything new. The same function decides this every time
from the same facts, so another crash in between changes nothing.

One flush per group is enough. The checksum covers the whole group, so a half-written
group is never valid, and the next group is only written after the flush.

One case cannot be told apart: damage to the very last group looks like a crash. It
is ignored and reported as unfinished. If there was a joint commit in it that another store knows to
be settled, it is noticed.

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
therefore move away at the warning level, before that happens.

**Reads** go to the shard's lead copy, which first confirms that it still leads.

**After an SSD failure,** its shards are rebuilt on another SSD or machine as new
copies. They must not restart empty under their old identity, because Raft could then
forget writes it had already accepted.

**Who owns what.** A small group of machines keeps the shared list of shards and their
locations, also using Raft. Which SSD holds a shard is each machine's own business.

**Raft library.** An existing one, not our own. Candidates are
[openraft](https://github.com/databendlabs/openraft), which runs on Tokio but whose API may
still change before 1.0, and [raft-rs](https://github.com/tikv/raft-rs), which leaves the log,
storage and network to us. Neither has been tried yet.

## Library API

A sketch of the operations, not final signatures. Everything that may need the disk is
`async`. `session`, `rollback` and `stores` only look at memory, so they are not.

| Operation | Result |
|---|---|
| `open(folders)` | Opens the database, creating it if needed. Each folder has a size limit |
| `session()` | A set of pending changes, separate from other sessions |
| `get(key)` | The whole value in memory with its data type, or nothing if the key is missing |
| `get_stream(key)` | The value as a Tokio `AsyncRead` that also knows its data type and size, or nothing if the key is missing |
| `set(key, value, type)` | Adds or replaces a value. The data type is required |
| `set_stream(key, input, type, size)` | Same, reading the value from any Tokio `AsyncRead`. Only the size is optional |
| `remove(key)` | Whether the key existed |
| `keys()` | All keys, one at a time and in no useful order |
| `commit()` | Saves all pending changes, or none of them |
| `rollback()` | Discards pending changes |
| `compact()` | Forces a full compaction, and waits for it |
| `stores()` | Each store's limit, used and free space, share of the hash range, and state |
| `set_limit(store, size)` | Changes a store's size limit |
| `drain(store)` | Moves everything off an SSD and takes it off the list |
| `execute(query)` | Runs a query and returns its result |
| `close()` | Finishes the commits that are waiting, stops the threads and unlocks the folders |

`keys()` does not show all shards at the same instant. A large value given to
`set_stream` is written to its slots straight away, but it is only visible after `commit`,
and `rollback` frees them.

**Keys** can be any bytes. A program can also give text, which stands for its bytes in UTF-8.

**Data types.** Every value has one. `block` means plain bytes, and anything else is a label.
The database saves the type and gives it back, but does not check that the bytes match it.
Replacing a value replaces its type as well. Any program can use its own labels. A later
version could use them, for example to return part of a value labelled as JSON.

## HTTP API

A sketch, in the same spirit:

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
- Each request is its own session. Changes not committed by the end of a `/query` request
  are discarded.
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

## Query language

| Query | Effect | Compared with C++ |
|---|---|---|
| `key = <text>` | Store the rest of the line as the value | Takes any text, and replaces an existing value |
| `key` | Read a value | `key.attr[0]` no longer reads part of a value |
| `del key` | Delete a key | Now works |
| `commit` | Save all changes or none | Same |
| `commit atomic` | Save all changes together, or refuse | New |
| `rollback` | Discard changes | New |
| `compact` | Force a full compaction | New |
| `$keys` | List keys | Same |
| `$stores` | List the stores and how full they are | New |
| `$stores` | List stores with their limit, space and state | New |
| `help` | Show help | Same |

`a = {"x": 1}` still works. It stores the text `{"x": 1}`, without the spaces around it, and
gives it the data type `text/plain; charset=utf-8`. Values with line breaks, binary data or
another data type go through HTTP or the library. The shell prints text and JSON, and shows only
the data type and size of anything else.

Command words such as `commit`, keys with spaces, line breaks or `=`, and keys that are not text
cannot be used in queries. The old `debug print` command is not carried over.

## Code layout

A Rust workspace under `crates/`. The C++ code stays in `legacy/` until step 10:

| Crate | Contents | Knows nothing about | Added in |
|---|---|---|---|
| `staticdb-types` | Keys and their hashes, key ranges, objects, errors | Files | Step 6 |
| `staticdb-bitmap` | Which numbers are free, for the slots of the page file | Everything else | Step 6 |
| `staticdb-files` | Everything that touches files: the disk, the page file with its places, files made of checked groups. For tests, a disk that can fail or lose power | Keys and commits | Step 6 |
| `staticdb-joint` | Decides whether a commit over several stores counts, while running and after a crash | Files and stores | Step 6 |
| `staticdb-disk` | One store on one SSD: WAL, memory tables, sorted tables, merging, large values, threads | Other stores | Step 6 |
| `staticdb-store` | The whole database: which store gets what, and moving data | What is inside a store | Step 6 |
| `staticdb` | The API for programs, later the query language | Where data is | Step 1 |
| `staticdb-cli` | Command-line shell | | Step 1 |
| `staticdb-server` | HTTP server, later replication and cluster | | Step 9 |
| `staticdb-python` | Python package, using PyO3 | | Step 10 |

```
staticdb ──► staticdb-store ──► staticdb-disk ──► staticdb-files ──► staticdb-bitmap
                   │                  └─────────► staticdb-joint
                   └── opens the disks and settles joint commits itself

All but staticdb-bitmap also use staticdb-types.
```

Rules for the borders between the crates:

- **Only downwards.** A crate uses the ones below it, and never the other way round. The compiler
  makes sure of that. Inside a crate, modules do not use each other in circles either.
- **Each file format stays inside the crate that writes the file.** `staticdb-disk` has the WAL, the
  manifest and the sorted tables. `staticdb-store` has the `STORE` file. `staticdb-files` only knows
  headers, groups and places. Only it knows slots and blocks, and `staticdb-bitmap` below it knows
  nothing but numbers.
- **Data is shared as the types of `staticdb-types`,** or as handles that say nothing about what is
  behind them, such as `Upload`, `Ticket` and `Transfer`.
- **Programs only use `staticdb`.** It passes on what they need from the others. Those can change at
  any time.
- **Tests that have to look inside** use the feature `testing` of the lower crates. It is never on in
  a normal build.

The license stays GPL v3.

## Rust structure

The modules up to step 6 exist. The others are planned, and the code samples are sketches.

### Modules

Roughly from the top layer down:

| Crate | Module | Job |
|---|---|---|
| `staticdb` | `query` | Reads and runs the query language. Step 7 |
| | `session` | Pending changes, commit and rollback. Step 7 |
| `staticdb-store` | `database` | What programs use |
| | `mover` | Moves ranges between stores, and decides when |
| | `router` | Finds the store for each key, splits commits, and puts their parts into the queues |
| | `opening` | Opens all stores, and lets them settle what a crash left open |
| | `members` | Which stores belong to a database. Makes, adds and removes them |
| `staticdb-disk` | `worker` | A store's threads and queues. This is the store that others use |
| | `transfer` | Copies a range of keys or whole partitions to another store |
| | `unfinished` | Decides how to go on with moves after a crash. Only for tests, until step 9 of the plan |
| | `stream` | Values as streams, for upload and download |
| | `buffers` | The pool of buffers for streams |
| | `store` | A store's logic: `opening` and recovery, `commits`, which of them are allowed (`planned`), their `checks`, `clearing`, and in `shared` reading, saving tables and merging |
| | `clearing` | Asks for keys whether they are still needed, and what is known about each table |
| | `compaction` | Chooses and merges sorted tables |
| | `levels` | Which sorted tables there are, and which of them can hold a key |
| | `memtable` | Recent changes in memory |
| | `cache` | Objects in memory that are in sorted tables too |
| | `table` | Builds and reads sorted tables. Keeps their indexes and filters in memory |
| | `large` | Which key has which large value |
| | `space` | How much space a store may take, and when it is full |
| | `manifest` | Which tables, ranges and places are in use |
| | `wal`, `entries` | Writes and replays the WAL, and what its entries look like |
| | `changes`, `handover` | The changes of a commit, and what it says when a range or partitions move |
| `staticdb-joint` | | Decides about joint commits |
| `staticdb-files` | `log`, `groups` | A file of groups with one flush each, used for the WAL and the manifest |
| | `pages` | Places in `pages.dat`: takes their room, writes and reads them in checked blocks |
| | `slots` | Who has which slots, so that none has two owners |
| | `disk` | The only module that touches files. Tests swap in a fake one |
| `staticdb-bitmap` | | The map of free slots |
| `staticdb-types` | `hash`, `ranges` | Key hash, key groups, hash ranges and partitions |
| | `territory` | Which keys belong to a store, and which partitions are moving |
| | `object`, `error`, `bytes` | Objects with their versions and data types, all errors, and reading numbers from files |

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
| Reading slots, and writing uploads | 16 disk threads per store, each with `pages.dat` opened for itself |
| Flushing uploads | 1 thread per store. All uploads that wait at the same time share one flush |
| Saving full memory tables | 1 thread per store. A second one puts the objects in the cache meanwhile |
| Merging sorted tables | 1 thread per store, which uses up to 4 more during a step |
| Moving data between stores | 1 thread per database |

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
- **A range is handed over by a commit,** which goes through the queues of both writers like any
  other. The store is chosen under a lock while a commit is put into the queue, so none can arrive
  after its range has moved.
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

- **Mixed-up numbers.** Owner, shard and commit numbers, versions and key hashes are separate types.
- **A commit with checks in several stores.** What a store gets with a commit says either that it has
  checks or that it is a part of a joint commit.

The compiler does not catch wrong calculations or steps in the wrong order around a crash.
The tests below are for those.

### Errors

There is one error type. The server turns it into HTTP codes:

| Error | HTTP | Meaning |
|---|---|---|
| `Invalid` | 400 | Bad key, data type, query or import, or a size that does not match |
| `Input` | none | The value could not be read from its stream, usually because the client is gone |
| `TooLarge` | 413 | The key, value or commit is over its limit |
| `Damaged` | 500 | A checksum is wrong. The error names the file and position |
| `ResultUnknown` | 500 | The change may or may not have been saved |
| `NotSaved` | 503 | Writing failed and nothing changed. It is safe to try again |
| `Changed` | 412 | The commit is based on an older version of an object. Nothing changed. Programs cannot get it before [step 9](#order-of-work) |
| `Unavailable` | 503 | The SSD is missing, or its store has stopped accepting writes |
| `StoreFull` | 507 | The store is full. From step 6 on, the error names it |
| `Io` | 500 | The disk could not be read or used |

A missing key is not an error in the library. It is an empty result. Opening a database can
also fail because it is locked, in the old format, or missing a store. Those errors never reach
HTTP.

### Dependencies

| Crate | Used for | Used by |
|---|---|---|
| `tokio` | Channels, semaphore and `AsyncRead` in the engine. The full runtime in the server, a small one in the shell and the Python package | All |
| `tokio-util` | `StreamReader` and `ReaderStream` | Server |
| `crc32fast` | Checksums | Disk, database |
| `siphasher` | The key hash | Types |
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

1. **Setup.** Done. The workspace, with the C++ moved to `legacy/`.
2. **WAL and memory table.** Done. One store with one shard, using the final WAL format and
   hashed keys, with the writer thread, an async `commit` and the folder lock. Tested on Windows
   only.
3. **Page file, sorted tables and manifest.** Done. Data can be larger than memory, and opening
   replays only recent changes. Tested on Windows only.
4. **Compaction.** Done. Old data no longer takes up space for good, and reads look in only a few
   tables. The `compact` command itself comes with the query language. Tested on Windows only.
5. **Large values and space limits.** Done. Large values are streamed in and out with little
   memory, each store stays under its size limit, and a full one can be emptied and used again.
   Tested on Windows only.
6. **Shards and several SSDs.** The code is done: commits over several SSDs are all or nothing, and
   data moves between them. The library is split into several crates. Tested on Windows only, and with
   only one real SSD. Before step 7, it is made simpler with
   [collections and partition keys](#planned-collections-and-partition-keys). It counts as done once
   that is built and tested.
7. **Database API and query language.**
   Done when every query above works, and bad input and old C++ databases give a clear error.
8. **Command-line shell.**
   Done when it can do everything `legacy/main.cpp` was meant to do.
9. **HTTP server.** The requests above, with login and encrypted connections.
   Done when the streaming tests below pass and the shell can use a remote database.
10. **Python package and cleanup.** PyO3 bindings, remote access and a new README, then
    remove the C++ and Django code.
    Done when the README examples run in Rust, in Python and over HTTP.

**Part two: several machines**

11. **Replication.** Three copies of each shard, using Raft.
    Done when stopping any one machine loses no committed data and writes continue.
12. **Cluster.** Adding machines, moving shards between them and balancing.
    Done when a cluster can grow and lose a machine while in use.

The Django site is not ported. Its `views.py` is blank in every commit, so that
code is not in git.

## Testing

`cargo test` runs everything. `cargo run --release --example speed -- <new folder>` measures
the disk that the folder is on.

**WAL**

- **Power cuts.** Cut the power at every single step. The test disk then keeps only what was
  flushed, plus a random part of the rest. No confirmed commit may be missing.
- **Killed programs.** Kill a real program while it commits, and check its data.
- **Cut-off commits.** Cut the WAL at every byte of the last group. Each time, the
  store must open in either the old state or the new one.
- **Damaged bytes.** Flip single bytes. Opening must fail, except in the last group,
  which must be reported as unfinished. A wrong value must never be returned.
- **Any bytes.** Store empty values, every possible byte, and copies of StaticDB's own files,
  then cut the WAL inside them. Values and data types must come back unchanged, and nothing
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

- **Small objects.** Store many small objects, some in one large key group. Every one must
  be found, and the memory for indexes and filters must stay under its limit.
- **Random use.** Add and remove tables thousands of times, with failures, crashes and reopens,
  against a simple model. No slot may ever have two owners, and none may be lost.
- **Tables.** Objects of every size, also around the size of a block and in large key groups, must
  come back unchanged. A damaged block must give an error for the keys in it and for no others.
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
  merged, given away and taken back. It must never give or leave behind something old.
- **Failures.** Fail at every step of saving a memory table and of forgetting a range. The cache has to
  change before anything else does.
- **Never back in time.** Threads read numbers that only go up, while tables are saved and merged and
  ranges move. Nobody may ever see a lower number than before.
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
- **Failures.** Fail at every step of saving a group with checks. Joint commits that are not decided yet,
  count, are given up or stay in doubt.
- **Nothing is lost.** Many tasks raise the same few numbers by reading, checking and trying again, while
  tables are saved and merged all the time. At the end, the numbers have to be exactly right. The same
  with failures and power cuts, where only the last save of each number may be unknown.
- **Random use.** The random tests of a disk also use checks, right and wrong ones, some of them looked
  up long before. After each step, all versions are compared with a simple model.
- **A table is saved at the same moment** in which the writer looks for newer changes, thousands of times.
- **Deliberate breaks.** Twenty-four rules were broken, one at a time. The tests noticed twenty-three at
  once, and the last one after a test for it was added.

**[Moving partitions](#moving-a-partition)**

- **Step by step.** After each step, everything that makes no sense then is tried on both disks. It gives
  an error and changes nothing. Who can read and change what is checked too, with the notes in memory,
  in a memory table that waits, in the manifest, and after merging.
- **Power cuts** at every step of a whole move, on either disk, with six outcomes each. Then the disks
  decide how to go on, in a third of the cases first without the one and in a third without the other.
  Each partition has one owner, every object has its last confirmed version, and no slot is lost. Both
  disks then move everything back, with another power cut right after.
- **Failures** in every way in which a disk can fail, at every step on either disk, without and with
  opening them again. Until then, everything can still be read, and nothing is deleted.
- **During the decision.** The same power cuts and failures while the disks are opened and decide.
- **Versions and slow reads.** A partition goes there, back and there again, with changes in between. What
  was looked up, and reads that began, at any moment end at every later one.
- **Random use** of two to four disks: commits with and without checks, slow reads, saving, merging, up to
  three moves at once, moves that are given up, failures, power cuts and missing disks. 600 runs with
  1,900 moves are part of the usual tests. `MOVES_SEEDS=<first>..<last>` does more. By hand, 40,000
  more runs were done, with 122,000 moves and 3.5 million confirmed commits. Nothing was lost.
- **With threads.** Many tasks raise the same few numbers while their partitions go round between three
  disks. At the end, the numbers are exactly right, nobody has ever seen one go down, and no version
  came twice. The same with failures and power cuts.
- **Deliberate breaks.** Thirty-three rules were broken, one at a time, among them the order of the notes
  and each row of the table. The tests noticed all of them. For one, a test had been added just before.

**[Clearing out](#clearing-out-what-is-not-needed)**

- **The central check.** After each step of most tests, everything on every disk is really read: all
  tables, memory tables, copies and the list of large values. Nothing may be there that was not needed at
  a number that the disk has ever said, also before a crash.
- **Step by step.** Exactly a tenth and a byte less, only deletes, only large values, everything and nothing.
  The number goes up while a table is read, merged or saved. The function panics, a table is damaged, there
  is no room, and there is always something to merge.
- **With moves.** The two disks were told different numbers, a copy was made before and arrives after, waits
  for long, or is made while large values go.
- **Power cuts and failures** in every way in which a disk can fail, at every step of clearing out two
  collections on two disks, in half of the cases while partitions move. Afterwards nothing that is needed
  is missing, no slot is lost, and a new pass finishes, also after another crash in the middle of it.
- **Random use.** The random test for moves also deletes collections and tells the disks one after the
  other. Once all disks have said that nothing is left of one, it is forgotten, and nothing of it may ever
  turn up again. By hand, 12,000 more runs were done, with 108,000 deleted collections, 24,000 moves and
  1 million confirmed commits. Nothing was lost, and no disk ever said too much.
- **With threads.** Many tasks use one collection after another while their partitions go round between
  three disks. A disk without anything to do finishes, and closing does not wait for it.
- **Deliberate breaks.** Forty-one rules were broken, one at a time. The tests noticed thirty-four at once,
  and the other seven after tests for them were added or made stricter.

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

**Shards and SSDs**

- **Joint commits.** Cut the power of all SSDs at every step, let single ones fail, and leave some
  out when opening. Every commit must be there completely or not at all, and no confirmed one may be
  missing.
- **Deciding.** Try all combinations of what a few stores can have saved, against a simple model.
- **Crash during a move.** Stop at every step. Each key must still have exactly one owner and its
  latest value, and data that was left behind must never come back.
- **Cleaning up.** Give ranges away and take them back at random points while tables are merged. Once
  a range is off the list, nothing of it may be left, and every other key must keep its newest value.
- **Missing SSD.** Leave a folder out. Its keys must give "unavailable", and all others must
  still work.
- **Adding and removing.** Stop at every step. The database must open again with all of its data.
- **Balance.** Fill one SSD past its warning level. Shards must move to the others until it is
  below it again.
- **Speed.** Measure writes with one, two and more SSDs. This is the check that several
  SSDs actually help.

**Several machines**

- **Simulated cluster.** Run many machines in one test process, with a fake network, disk
  and clock. Drop messages, cut connections and crash machines at random. A write that was
  reported as saved must never disappear.

### Still to test

The planned change to [collections and partition keys](#planned-collections-and-partition-keys)
removes joint commits and changes how data moves. It makes sense to do these checks after it, and
those about joint commits are then no longer needed.

Step 6 works and has tests for all of its parts, but these checks were put off while the code was
split into several crates:

- **Longer crash runs with moves of today's store.** So far, 6,000 random runs with five lives each were
  done, with 46,000 moves and 352,000 confirmed commits. Nothing was lost. Large values that move, and
  stores that are nearly full, are rare in them.
- **Power cuts at every step** of emptying a store and of taking it off the list. For moving partitions
  in the new way, this is done, but only for the disks, without the store.
- **Deliberate breaks.** Break each safety rule of joint commits, moves and cleaning up, one at a
  time. A test has to notice every one.
- **Reviews** of joint commits, moves and opening by somebody who did not write them.
- **Speed.** Commits over several stores, the wait for keys that are moving, and whether anything
  got slower for a single store. Two real SSDs are needed to see whether they are faster than one.
- **A full store** that gives data away, and one that runs full while it takes some. In the new way, only
  a copy that does not fit is tested, and a full disk that drops one.
- **Moves and clearing out on a real disk.** All crashes of these are simulated. No real program was killed
  during a move or while something was cleared out, and the measured moves were between two folders on one
  SSD.
- **Clearing out a large disk.** The largest one had 1 GB. How long it takes with 1 TB, and how much that
  slows down reads that really come from the SSD, was not measured.
- **A disk that cannot read a table** for another reason than damage leaves it alone until the next number
  or the next opening, and tells nobody. Only `cleared` stays where it is.
- **Damage in a copy.** Nobody reads the copy back before the old disk gives the partitions away. If the
  SSD has damaged it, that is noticed when it is read. Until the release, the old disk still has all of it.
- **Other systems.** Nothing was tried on Linux yet.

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
others come from reading the code and were not tested. The C++ code now lives in
`legacy/`.

| Problem | Where |
|---|---|
| Does not compile on current GCC (tried with 16.2): `<< std::cout` is used where `std::endl` was meant, in three places | `legacy/src/Engine/DataNode.h` |
| `del key` always fails: the parser stores the name as the value, but delete reads the key | `legacy/src/Parser.h`, `legacy/src/Tokens/BasicTokens.h` |
| Storing to an existing key is an error, so queries can neither update nor delete | `legacy/src/StringMapper.h` |
| A commit writes over the current index before the header points to the new one, so a crash can lose the database | `legacy/src/Engine/Base.h`, `legacy/src/Engine/DataManager.h` |
| The password is stored as plain text and the data is not encrypted | `legacy/src/Engine/DataManager.h` |
