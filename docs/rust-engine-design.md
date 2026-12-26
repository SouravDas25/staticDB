# StaticDB in Rust: engine design

Status: step 1 (setup) is under way. Written 2026-12-26.

## Goal

Rewrite StaticDB in Rust with its own storage engine and a new file format. It
stays what it is today: a small, file-based JSON store with a simple query
language, usable as a library, from a shell and from Python.

The main thing the new engine adds is safe commits: after a crash, the database
opens in either the state before the last commit or the state after it.

Not goals for the first version:

- Opening database files made by the C++ version.
- Encryption or passwords.
- Holding more keys than fit in memory.
- Several programs using one database at the same time.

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

## Core design

The database is one append-only file plus an in-memory index that maps each key
to the position of its latest value. Existing data is never overwritten.

The C++ version already keeps every key in memory, so this adds no new limit.
The alternative, a B-tree on disk, would handle more keys than fit in memory and
would not need to read the file on open, but it is far more work.

The costs of this choice:

- Opening reads the whole file, so it slows down as the file grows.
- Old values take up space until the file is compacted.

## File format

**Header**, once at the start of the file:

- A new signature. Files that start with the old `staticDB V1.0` signature get a
  clear "old format" error.
- A format version.
- Spare flags, kept for later features such as encryption.

**Records**, one after another:

| Field | Meaning |
|---|---|
| Checksum | Covers the rest of the record |
| Type | `Put`, `Delete` or `Commit` |
| Key length, value length | Sizes of the next two fields |
| Key | UTF-8 text |
| Value | JSON text, for `Put` only |

## How it works

**Commit.** Changes wait in memory. A commit appends them all, adds a `Commit`
record, and flushes the file to disk. The commit counts only once that final
record is safely written.

**Open.** The file is replayed from the start, and only batches that end in a
valid `Commit` are applied.

- An unfinished batch at the end of the file is dropped. This is what a crash
  during a commit leaves behind.
- If a valid commit follows the damaged part, the damage is in the middle of the
  file. Opening fails with an error so that no data is lost silently.

**Read.** The index gives the position, and the value is read from the file.
Uncommitted changes are visible to the program that made them.

**Compact.** Live data is written to a new file and flushed, and that file then
replaces the old one.

**Locking.** A separate lock file stops two programs from opening the same
database. It is separate because compaction replaces the database file itself.

## Library API

A sketch of the operations, not final signatures:

| Operation | Result |
|---|---|
| `open(path)` | Opens the database, creating it if needed |
| `get(key)` | The value, or nothing if the key is missing |
| `set(key, value)` | Adds or replaces a value |
| `remove(key)` | Whether the key existed |
| `keys()` | All keys |
| `commit()` | Makes pending changes permanent |
| `rollback()` | Discards pending changes |
| `compact()` | Reclaims space |
| `execute(query)` | Runs a query and returns a typed result |

## Query language

| Query | Effect | Compared with C++ |
|---|---|---|
| `key = <json>` | Store a value | Now replaces an existing value |
| `key`, `key.attr[0]` | Read a value or part of it | Same |
| `del key` | Delete a key | Now works |
| `commit` | Save changes | Same |
| `rollback` | Discard changes | New |
| `compact` | Reclaim space | New |
| `$keys` | List keys | Same |
| `help` | Show help | Same |

Command words such as `commit` cannot be used as keys in queries. The old
`debug print` command is not carried over.

## Code layout

A Rust workspace under `crates/`. The C++ code stays in `legacy/` until the last
step:

| Crate | Contents | Replaces |
|---|---|---|
| `staticdb` | Storage engine, API, query language | `legacy/src/` |
| `staticdb-cli` | Command-line shell | `legacy/main.cpp` |
| `staticdb-python` | Python package, using PyO3; added in step 7 | `Python Driver/` |

`serde_json` replaces the bundled `json.hpp`. The license stays GPL v3.

## Steps

1. **Setup.** The workspace, with the C++ moved to `legacy/`.
   Done when an empty library builds and its tests run.
2. **Storage engine.** Format, commit and recovery.
   Done when the tests in the next section pass.
3. **Database API.** The operations above, except `compact` and `execute`, plus
   locking.
   Done when a second open of the same database is refused.
4. **Query language.** Parser and typed results.
   Done when every query above except `compact` works and bad input gives a
   clear error.
5. **Command-line shell.**
   Done when it can do everything `legacy/main.cpp` was meant to do.
6. **Compaction.** Includes the `compact` query.
   Done when a crash at any point leaves a usable database.
7. **Python package and cleanup.** PyO3 bindings and a new README, then remove
   the C++ and Django code.
   Done when the README examples run in Rust and Python.

The Django site is not ported. Its `views.py` is blank in every commit, so that
code is not in git.

## Testing the storage engine

- **Cut-off commits.** Cut the file at every byte of the last commit. Each time,
  the database must open in either the old state or the new one.
- **Damaged bytes.** Flip single bytes. The damage must be detected and must
  never produce a wrong value.
- **Random operations.** Run thousands of random operations, with reopens, against
  both the database and a plain in-memory map. They must always agree.

## Before step 2

Rust 1.98.1 is installed on the development machine, but it cannot link programs:
a small test failed with ``linker `link.exe` not found``. Until that is fixed,
`cargo check` works but `cargo build` and `cargo test` do not. Install the Visual Studio
Build Tools with the C++ option. The GNU toolchain would also work, but it needs a
separate Rust install because `rustup` is not present.

## Still to decide

- The exact size and order of each field, and the checksum algorithm. Needed
  before step 2.
- What happens when a commit fails partway without a crash, for example on a full
  disk. Needed before step 2.
- Size limits for keys and values. Needed before step 2.
- Whether compaction ever runs by itself or only on request. Needed before step 6.
