# StaticDB
A key-value store for any kind of data.

**StaticDB is being rewritten in Rust.** The engine works: commits survive crashes, data can be
larger than memory, large values are streamed in and out, space from replaced and deleted data is
reused, and a size limit is never passed. Objects are in collections, which are like tables. A
database can be spread over several SSDs, and data moves to where there is more room. That newest
part still needs more testing. There is no shell or server yet.
See the [design and plan](./docs/rust-engine-design.md).

```rust
use staticdb::{Changes, DataType, Database, Keys};

let db = Database::open("my-data").await?;
let orders = db.create_collection("orders", Keys::WithPartition).await?;
let photos = db.create_collection("photos", Keys::Plain).await?;

// All changes of a commit have the same partition key, so they are on one SSD.
let mut changes = Changes::new();
changes.set(&orders, ("user1", "order-17"), *b"2 lamps", DataType::Block)?;
changes.delete(&orders, ("user1", "order-16"))?;
db.commit(changes).await?;

let order = orders.get(("user1", "order-17")).await?;
let photo = photos.get_stream("beach.jpg").await?;
```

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


