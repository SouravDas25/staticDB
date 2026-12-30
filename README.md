# StaticDB

StaticDB saves objects and files on your own computer, in collections, which are like tables. What it has saved
survives crashes and power cuts, and it can be more than fits in memory, spread over several SSDs. You can use it from
the command line, from Python and from Rust, and each of them reads what the others have saved.

- [API](./docs/api.md): all commands and functions, errors, settings and limits
- [Architecture](./docs/architecture.md): how it works inside
- [Design and plan](./docs/rust-engine-design.md): every detail, the reasons, and what comes next

## What you get

This is what happens when a program changes an order, and what each step is good for:

![The six steps of a save, and what each one gives you. 1: the partition key picks the SSD, so all orders of a user are
found at once. 2: versions are compared, so no change gets lost. 3: the log is flushed before the answer, so what is saved
survives a power cut, and all who wait share one flush. 4: memory keeps what is used often. 5: everything else is only on
the SSD, so there can be more data than fits in memory. 6: each 4 KB has a checksum, so damaged data is an error and not
a wrong answer.](./docs/benefits.svg)

The numbers were measured on one Windows computer with one SSD, with objects of 100 bytes. The reads are from 256 callers
that mostly want the same 1% of 5 million objects. Lists, and reads without the cache, mostly came from the memory of
Windows. How much faster several SSDs are was not measured yet. The [design](./docs/rust-engine-design.md) has all
measurements.

## Command line

Until there are finished packages, this needs [Rust](https://rustup.rs) to build it:

```
cargo install --git https://github.com/SouravDas25/staticDB staticdb-cli
staticdb my-data new
staticdb my-data
```

The second line makes a database in the folder `my-data`, and the third one opens it. Then every command is one
sentence:

```
my-data> create orders with partition key = user, id = order_id number
created orders
my-data> insert orders user = anna, order_id = 16, price = 20, paid = true
saved
my-data> insert orders user = anna, order_id = 17, price = 50, paid = false
saved
my-data> get orders where user = anna
user   order_id   price   paid
anna         16      20   true
anna         17      50   false
my-data> update orders where user = anna, order_id = 17 set price = 60
changed: price = 60
my-data> get orders where user = anna, order_id = 17
user      anna
order_id  17
price     60
paid      false
my-data> quit
```

The ID tells the orders of a user apart. The partition key is optional. Everything with the same one is together on
one SSD, so the orders of a user are found quickly. The other fields can be different in every object.

`help` shows the other sentences, for example how to copy photos and other files into a database, and how to save
several changes together. A whole sentence also works without opening the database first. Then it needs double quotes,
and single ones inside:

```
staticdb my-data "get users where name = 'Anna B'"
staticdb my-data --json "get orders"
staticdb my-data < commands.txt
```

`--json` is for other programs, with one object in each line. PowerShell does not know `<`. There, write
`Get-Content commands.txt | staticdb my-data`. But the PowerShell of Windows itself makes a `?` out of letters like `é`
on the way, so for them it has to be `cmd /c "staticdb my-data < commands.txt"`.

For several SSDs, give a folder on each of them, every time: `staticdb D:/data E:/data new`. Or write them into a
[config file](#config-file) once.

## Python

This needs Python 3.10 or newer, and Rust too:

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

For several SSDs, give one folder on each: `staticdb.open("D:/data", "E:/data")`, or a [config file](#config-file).
Several threads can use everything at once, and `help(staticdb)` says more. To test the package, run `uv run pytest`
in `crates/staticdb-python`.

## Rust

A program needs these two, and any async runtime:

```toml
[dependencies]
staticdb = { git = "https://github.com/SouravDas25/staticDB" }
serde = { version = "1", features = ["derive"] }
```

```rust
use serde::{Deserialize, Serialize};
use staticdb::{Database, Record};

#[derive(Serialize, Deserialize, Record)]
struct Order {
    #[partition_key] // Optional. All orders of a user are on one SSD.
    user: String,
    #[id]
    order_id: u64,
    price: u32,
}

let db = Database::open("my-data").await?;
let orders = db.collection::<Order>("orders").await?; // finds it or makes it
orders.insert(&order).await?; // an error if there is one already, `put` replaces it
let found: Option<Order> = orders.get(("user1", 17)).await?;
orders.update(("user1", 17), |order| order.price = 60).await?;
let was_there: bool = orders.delete(("user1", 16)).await?;

let mut all = orders.list("user1")?; // sorted by ID, `list_all` gives everything
while let Some(order) = all.next().await? {
    println!("{}: {}", order.order_id, order.price);
}

// Photos and other files are plain bytes, and are streamed. These have a partition key and an ID too.
let photos = db.files("photos", ("user", "name")).await?;
photos.insert(("user1", "beach.jpg"), file, None).await?;
let photo = photos.get_stream(("user1", "beach.jpg")).await?;

// Several changes with the same partition key are saved together or not at all.
let mut t = db.transaction();
t.update(&orders, ("user1", 17), |order| order.price = 0).await?;
t.delete_file(&photos, ("user1", "beach.jpg"))?;
t.commit().await?;
```

No change gets lost if several tasks update the same order at once. A struct can get new fields later, with
`#[serde(default)]`, and lose old ones. See the documentation of `Record`.

## Config file

With several SSDs, or settings of your own, write them into one file, so that all programs open the database in the same way:

```toml
# shop.toml
folders = [
  { path = "D:/data", limit = "500 GB" },
  { path = "E:/data" },  # Without a limit, it can take 80% of the disk.
]
cache_memory = "1 GB"    # For each folder: objects that are kept in memory
```

It is opened like a folder:

| From | Open it |
|---|---|
| Command line | `staticdb shop.toml`, and `staticdb shop.toml new` to make the database |
| Python | `staticdb.open("shop.toml")` |
| Rust | `Database::open("shop.toml").await?` |

[Config file](./docs/api.md#config-file) in the API has all settings.

## What it does not do yet

- There is no server. Only one program at a time can have a database open, on the same computer.
- Objects can only be searched by their partition key and ID. `get orders` reads the whole database.
- Which SSD has what is decided when a database is made. None can be added later.
- Nothing is encrypted.

## The C++ version

The first version, from 2017 and 2018, was written in C++, with a driver for Python and a website in Django. It is
[in the history](https://github.com/SouravDas25/staticDB/tree/063ba2f/legacy) of this repository, and so are its
[drawings](https://github.com/SouravDas25/staticDB/tree/063ba2f/UML).

## License

[GNU General Public License, version 3](./LICENSE)
