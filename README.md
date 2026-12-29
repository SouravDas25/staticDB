# StaticDB
A key-value store for any kind of data.

Programs save structs and get structs back, commits survive crashes, data can be larger than memory, large
files are streamed in and out, space from replaced and deleted data is reused, and a size limit is never
passed. Objects are in collections, which are like tables. A database can be spread over several SSDs. Which
one has what is decided when the database is made, so none can be added later. It can be used from Rust,
from Python and from the command line, and all of them read what the others have saved. There is no server
yet.
See the [design and plan](./docs/rust-engine-design.md).

## Rust

A program needs these two, and any async runtime:

```toml
[dependencies]
staticdb = { git = "https://github.com/SouravDas25/staticDB" }
serde = { version = "1", features = ["derive"] }
```

```rust
use serde::{Deserialize, Serialize};
use staticdb::{Changes, Database, Keys, Record};

#[derive(Serialize, Deserialize, Record)]
struct Order {
    #[partition_key] // Optional. All orders of a user are on one SSD.
    user: String,
    #[key]
    id: String,
    price: u32,
}

let db = Database::open("my-data").await?;
let orders = db.create_collection::<Order>("orders").await?;
orders.put(&order).await?;
let found: Option<Order> = orders.get(("user1", "order-17")).await?;
orders.delete(("user1", "order-16")).await?;

// Only if nobody has saved it since. Otherwise, this gives `Error::Changed`.
if let Some((mut order, version)) = orders.get_with_version(("user1", "order-17")).await? {
    order.price += 1;
    orders.replace(&order, version).await?;
}

// Photos and other files are plain bytes, and can be streamed.
let photos = db.create_files("photos", Keys::WithPartition).await?;
let upload = photos.upload(("user1", "beach.jpg"), file, None).await?;

// Several changes with the same partition key are saved together or not at all.
let mut changes = Changes::new();
changes.put(&orders, &order)?;
changes.set_uploaded(&photos, ("user1", "beach.jpg"), upload)?;
db.commit(changes).await?;
let photo = photos.get_stream(("user1", "beach.jpg")).await?;
```

A struct can get new fields later, with `#[serde(default)]`, and lose old ones. See the documentation of
`Record`.

## Python

Python 3.10 or newer. Until there are finished packages, this needs [Rust](https://rustup.rs) to build it:

```
pip install "staticdb @ git+https://github.com/SouravDas25/staticDB#subdirectory=crates/staticdb-python"
```

```python
from dataclasses import dataclass

import staticdb


@dataclass
class Order:
    user: str
    order_id: int
    price: int


with staticdb.open("my-data") as db:
    # This finds the collection or makes it. The partition key is optional. All orders of a user are on one SSD.
    orders = db.collection("orders", Order, partition_key="user", id="order_id")
    orders.insert(Order("user1", 17, 50))  # An `ExistsError` if there is one already. `put` replaces it.
    order = orders.get(user="user1", order_id=17)  # None if there is none
    orders.update(user="user1", order_id=17, set={"price": 60})
    for order in orders.list(user="user1"):  # Without a user, it lists everything.
        print(order)
    was_there = orders.delete(user="user1", order_id=16)

    # Only if nobody has saved it since. Otherwise, this raises `ChangedError`.
    if found := orders.get_with_version(user="user1", order_id=17):
        order, version = found
        order.price += 1
        orders.replace(order, version)

    # Photos and other files are bytes or open files, and can be streamed.
    photos = db.files("photos", partition_key="user", id="name")
    with open("beach.jpg", "rb") as file:
        photos.insert(file, user="user1", name="beach.jpg")
    with photos.get_stream(user="user1", name="beach.jpg") as photo:
        start = photo.read(1000)
    for photo in photos.list(user="user1"):
        print(photo)  # {"user": "user1", "name": "beach.jpg", "size": 1234}

    # Several changes with the same partition key are saved together at the end, or not at all.
    with db.transaction() as t:
        t.insert(orders, Order("user1", 18, 20))
        t.delete(photos, user="user1", name="old.jpg")
```

For several SSDs, give one folder on each: `staticdb.open("D:/data", "E:/data")`. Several threads can use
everything at once, and `help(staticdb)` says more. To test the package, run `uv run pytest` in
`crates/staticdb-python`.

## Command line

This installs the program `staticdb`:

```
cargo install --git https://github.com/SouravDas25/staticDB staticdb-cli
```

It can look into every database, also one that a program in Rust or Python has made, and shows objects as
JSON:

```
staticdb my-data new
staticdb my-data create orders partition-key
staticdb my-data get orders user1 order-17
staticdb my-data create photos partition-key
staticdb my-data upload photos user1 beach.jpg C:/pictures/beach.jpg
```

Without a command, it asks for them one after the other:

```
> put orders user1 order-17 {"user": "user1", "id": "order-17", "price": 50}
saved
> get orders user1 order-17
{"user": "user1", "id": "order-17", "price": 50}
```

`staticdb help` shows all commands. For several SSDs, give all folders: `staticdb D:/data E:/data collections`.
Only one program at a time can have a database open. PowerShell takes the quotes out of an object on the
command line. There, write `'{"id": "a"}' | staticdb my-data put notes a -`, or use the shell.

## The C++ version

The first version, from 2017 and 2018, was written in C++, with a driver for Python and a website in Django. It is
[in the history](https://github.com/SouravDas25/staticDB/tree/063ba2f/legacy) of this repository.

## License

[GNU General Public License, version 3](./LICENSE)
