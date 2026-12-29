# StaticDB
A key-value store for any kind of data.

**StaticDB is being rewritten in Rust.** The engine works: programs save structs and get structs back,
commits survive crashes, data can be larger than memory, large files are streamed in and out, space
from replaced and deleted data is reused, and a size limit is never passed. Objects are in
collections, which are like tables. A database can be spread over several SSDs. Which one has what is
decided when the database is made, so none can be added later. It can be used from Rust and Python, and
both can read what the other one has saved. There is no shell or server yet.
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
from staticdb import Key, PartitionKey


@dataclass
class Order:
    user: PartitionKey[str]  # Optional. All orders of a user are on one SSD.
    id: Key[str]
    price: int


with staticdb.open("my-data") as db:
    orders = db.create_collection("orders", Order)
    orders.put(Order("user1", "order-17", 50))
    order = orders.get(("user1", "order-17"))  # None if there is none
    orders.delete(("user1", "order-16"))

    # Only if nobody has saved it since. Otherwise, this raises `ChangedError`.
    if found := orders.get_with_version(("user1", "order-17")):
        order, version = found
        order.price += 1
        orders.replace(order, version)

    # Photos and other files are plain bytes, and can be streamed.
    photos = db.create_files("photos", partition_key=True)
    with open("beach.jpg", "rb") as file:
        upload = photos.upload(("user1", "beach.jpg"), file)

    # Several changes with the same partition key are saved together or not at all.
    changes = staticdb.Changes()
    changes.put(orders, order)
    changes.set(photos, ("user1", "beach.jpg"), upload)
    db.commit(changes)
    with photos.get_stream(("user1", "beach.jpg")) as photo:
        start = photo.read(1000)
```

For several SSDs, give one folder on each: `staticdb.open("D:/data", "E:/data")`. Several threads can use
everything at once, and `help(staticdb)` says more. To test the package, run `uv run pytest` in
`crates/staticdb-python`.

## Folders

- `crates/`: the new Rust workspace.
- `legacy/`: the original C++ version, described below.

# C++ version
A Json DataStore Engine written in C++.

1. `Only Header` Import Library.
2. Direct `JSON` Storage.
3. File Based Database.
4. Extremely light weight.
5. Extended With `Cython` to import in `Python`.

## Dependencies
 1. [JSON for Modern C++](https://nlohmann.github.io/json/) 
 2. File Object Wrapper by Aaron McKinney.
 

## License
[GNU GENERAL PUBLIC LICENSE Version 3](./LICENSE)

## Examples

##### Storing Data
```C++
#include "Database.h"

using Database = StaticDB::Database;
using namespace std;

int main() {
    Database db;
    db.open(filename,password);
    
    json j = { 
        { "username" , "John Doe"},
        { "type" , "admin"},
    };
    string key = "user";
    db.store(key,j);
    
    db.commit();
    db.close();
}
```

##### Retrieving Data
```C++
#include "Database.h"

using Database = StaticDB::Database;
using namespace std;

int main() {
    Database db;
    db.open(filename,password);
    
    string key = "user";
    json j = db.fetch(key);
    cout << j;
    
    db.close();
}
```

##### Deleting Data
```C++
#include "Database.h"

using Database = StaticDB::Database;
using namespace std;

int main() {
    Database db;
    db.open(filename,password);
    
    string key = "user";
    bool b = db.forget(key);
    if(b) cout << "Deleted Succussfully";
    
    db.close();
}
```

##### CRUD with Query
```C++
#include "Database.h"

using Database = StaticDB::Database;
using namespace std;

int main() {
    Database db;
    string query;
    db.open(filename,password);
    
    query = " key = { \"Apple\" : 50 } ";
    string response = db.execute(query);
    cout << response;
    
    db.close();
}
```


