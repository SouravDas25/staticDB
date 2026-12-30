//! What a person sees who types sentences. What the whole program does is in `tests/shell.rs`.

use std::env;
use std::fs as files;
use std::path::{Path, PathBuf};

use super::*;

/// An empty folder for one test, in the folder for the files of tests.
fn folder(name: &str) -> PathBuf {
    let program = env::current_exe().unwrap();
    let target = program
        .ancestors()
        .find(|folder| folder.ends_with("target"));
    let folder = target
        .unwrap_or(&env::temp_dir())
        .join("tmp/staticdb-cli")
        .join(name);
    if folder.exists() {
        files::remove_dir_all(&folder).unwrap();
    }
    files::create_dir_all(&folder).unwrap();
    folder
}

/// Types this, and gives what is on the screen, but without what was typed.
fn typed(folder: &Path, input: &str, is_json: bool) -> String {
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    let mut output = Vec::new();
    runtime.unwrap().block_on(async {
        let database = Database::open(folder.join("my-data")).await.unwrap();
        let mut shell = Shell {
            database: &database,
            name: "my-data",
            is_json,
            is_typed: true,
            input: &mut input.as_bytes(),
            output: &mut output,
            waiting: None,
        };
        shell.ask().await.unwrap();
        database.close().await;
    });
    String::from_utf8(output).unwrap()
}

const BEGIN: &str = "help shows what you can write, and quit ends.\n";

/// Types what comes after each `my-data>`, and compares all the answers. What would be on `C:` is in this
/// folder.
fn session(folder: &Path, session: &str) {
    let here = format!("{}/", folder.display());
    let (mut input, mut expected) = (String::new(), BEGIN.to_owned());
    for line in session.lines() {
        if let Some(sentence) = line.strip_prefix("my-data> ") {
            let words = sentence
                .split(' ')
                .map(|word| match word.strip_prefix("C:/") {
                    Some(name) => format!("\"{here}{name}\""),
                    None => word.to_owned(),
                });
            input += &words.collect::<Vec<_>>().join(" ");
            input += "\n";
            expected += "my-data> ";
        } else {
            expected += &line.replace("C:/", &here);
            expected += "\n";
        }
    }
    let said = typed(folder, &input, false);
    // This way, a difference is easier to find.
    let [said, expected] = [&said, &expected].map(|text| text.lines().collect::<Vec<_>>());
    for (at, line) in expected.iter().enumerate() {
        assert_eq!(said.get(at), Some(line), "line {at} of what was said");
    }
    assert_eq!(said.len(), expected.len(), "{:?}", said.last());
}

/// What the user has seen and wanted.
#[test]
fn it_looks_like_this() {
    let folder = folder("looks");
    files::write(folder.join("beach.jpg"), vec![7; 2_104_332]).unwrap();
    let preparation = "create photos for files with partition key = user, id = name
        create users with id = name\n";
    typed(&folder, preparation, false);
    session(
        &folder,
        "\
my-data> create orders with partition key = user, id = order_id number
created orders
my-data> insert orders user = user1, order_id = 17, price = 50, paid = false
saved
my-data> insert orders user = user1, order_id = 16, price = 20, paid = true
saved
my-data> insert photos user = user1, name = beach.jpg from C:/beach.jpg
saved
my-data> get orders where user = user1
user    order_id   price   paid
user1         16      20   true
user1         17      50   false
my-data> get orders where user = user1, order_id = 17
user      user1
order_id  17
price     50
paid      false
my-data> update orders where user = user1, order_id = 17 set price = 60
changed: price = 60
my-data> delete orders where user = user1, order_id = 16
deleted
my-data> show collections
collection   partition key   id                holds
orders       user            order_id number   objects
photos       user            name              files
users        -               name              objects
my-data> begin
Changes are saved with commit, or dropped with rollback.
my-data> insert orders user = user1, order_id = 18, price = 20
noted, not saved yet
my-data> commit
saved
my-data> get photos where user = user1
user    name           size
user1   beach.jpg   2104332
my-data> get photos where user = user1, name = beach.jpg to C:/copy.jpg
copied to C:/copy.jpg
my-data> quit
",
    );
    let copy = files::read(folder.join("copy.jpg")).unwrap();
    assert!(copy == vec![7; 2_104_332]);
}

/// Every sentence in "Commands" in the plan, and every answer.
#[test]
fn everything_in_the_plan_works() {
    let folder = folder("plan");
    files::write(folder.join("beach.jpg"), b"photo").unwrap();
    session(
        &folder,
        "\
my-data> show collections
There are no collections yet.
my-data> create orders with partition key = user, id = order_id number
created orders
my-data> create users with id = name
created users
my-data> create photos for files with partition key = user, id = name
created photos
my-data> create orders with id = name
There is a collection orders already.
my-data> get orders
Nothing in it yet.
my-data> insert orders user = user1, order_id = 17, price = 50
saved
my-data> get orders where user = user1, order_id = 17
user      user1
order_id  17
price     50
my-data> get orders where user = user1
user    order_id   price
user1         17      50
my-data> get orders
user    order_id   price
user1         17      50
my-data> get orders where user = user1, order_id = 99
Nothing found.
my-data> get orders where user = user2
Nothing found.
my-data> update orders where user = user1, order_id = 17 set price = 60
changed: price = 60
my-data> update orders set price = 70, paid = true where user = user1 and order_id = 17;
changed: price = 70, paid = true
my-data> insert orders user = user1, order_id = 16, price = 20
saved
my-data> delete orders where user = user1, order_id = 16
deleted
my-data> insert photos user = user1, name = beach.jpg from C:/beach.jpg
saved
my-data> get photos where user = user1, name = beach.jpg to C:/copy.jpg
copied to C:/copy.jpg
my-data> get photos where user = user1, name = beach.jpg
user  user1
name  beach.jpg
size  5
my-data> insert users name = \"Anna B\", zip = \"01234\", tags = [1, 2], home = {\"city\": \"Dublin\"}, note = null
saved
my-data> get users where name = 'Anna B'
name  Anna B
zip   01234
tags  [1, 2]
home  {\"city\": \"Dublin\"}
note  null
my-data> get order where user = user1
There is no collection order. Did you mean orders?
my-data> get orders where order_id = 17
Say which user too: where user = ..., order_id = ...
my-data> get orders where price = 50
orders can only be searched by user and order_id, not by price.
my-data> insert orders user = user1, order_id = 17, price = 5
There is one already with user = user1, order_id = 17. To change it, use update.
my-data> update orders where user = user1, order_id = 17 set price = cheap
price is a number, so cheap does not fit.
my-data> update orders where user = user1, order_id = 17 set order_id = 5
order_id cannot change, because it says which one it is.
my-data> delete orders where user = user1
Say which one: where user = ..., order_id = ...
my-data> update orders where user = user1, order_id = 99 set price = 5
There is none with user = user1, order_id = 99.
my-data> delete orders where user = user1, order_id = 99
There is none with user = user1, order_id = 99.
my-data> gett orders
I do not know gett. Try help.
my-data> begin
Changes are saved with commit, or dropped with rollback.
my-data> update orders where user = user1, order_id = 17 set price = 80
noted, not saved yet
my-data> get orders where user = user1
user    order_id   price   paid
user1         17      70   true
my-data> rollback
nothing was changed
my-data> begin
Changes are saved with commit, or dropped with rollback.
my-data> update orders where user = user1, order_id = 17 set price = 90
noted, not saved yet
my-data> insert orders user = user2, order_id = 1
Between begin and commit, everything needs the same partition key. It was user1, not user2.
my-data> delete photos where user = user1, name = beach.jpg
noted, not saved yet
my-data> commit
saved
my-data> get orders where user = user1
user    order_id   price   paid
user1         17      90   true
my-data> get photos
Nothing in it yet.
my-data> compact
done
my-data> drop orders
This deletes orders and everything in it. To do that, write: drop orders forever
my-data> drop orders forever
deleted orders
my-data> get orders
There is no collection orders.
my-data> show collections
collection   partition key   id     holds
photos       user            name   files
users        -               name   objects
my-data> quit
",
    );
}

#[test]
fn the_session_in_the_readme_is_true() {
    let readme = concat!(env!("CARGO_MANIFEST_DIR"), "/../../README.md");
    let readme = files::read_to_string(readme).unwrap();
    let from = readme.find("my-data> ").unwrap();
    let to = readme[from..].find("```").unwrap();
    session(&folder("readme"), &readme[from..][..to]);
}

/// What the plan does not have word for word.
#[test]
fn other_problems_are_said_plainly() {
    let folder = folder("problems");
    files::write(folder.join("beach.jpg"), b"photo").unwrap();
    session(
        &folder,
        "\
my-data> create orders with partition key = user, id = order_id number
created orders
my-data> create users with id = name
created users
my-data> create hashes for files with id = hash bytes
created hashes
my-data> create same with partition key = a, id = a
the partition key and the ID need different names
my-data> insert orders user = user1, price = 5
orders needs user and order_id.
my-data> insert users city = Dublin
users needs name.
my-data> insert orders user = \"\", order_id = 1
a key or partition key cannot be empty
my-data> insert orders user = user1, order_id = 1.5
order_id is a whole number, so 1.5 does not fit.
my-data> insert orders user = user1, order_id = 1, price = 99999999999999999999
99999999999999999999 does not fit in 64 bits. In quotes, it is text.
my-data> insert orders user = user1, order_id = 1 from C:/beach.jpg
from is only for files, and orders has objects.
my-data> get orders where user = user1, order_id = 1 to C:/new
to is only for files, and orders has objects.
my-data> insert orders user = user1 order_id = 1
Write a comma before order_id.
my-data> insert orders user = 5, order_id = 1, name = Anna, price = 1.5, tags = [1], home = {}, paid = true
saved
my-data> update orders where user = 5, order_id = 1 set name = 5
name is text, so 5 does not fit without quotes.
my-data> update orders where user = 5, order_id = 1 set price = 2, tags = {}
tags is a list, so {} does not fit.
my-data> update orders where user = 5, order_id = 1 set price = 2, name = \"5\", new = 1.50, home = null
changed: price = 2.0, name = 5, new = 1.5, home = null
my-data> update orders where user = 5, order_id = 1
Say what changes: set ... = ...
my-data> update orders set price = 3
Say which one: where user = ..., order_id = ...
my-data> update users where name = x set name = y
name cannot change, because it says which one it is.
my-data> get users where city = Dublin
users can only be searched by name, not by city.
my-data> delete users
Say which one: where name = ...
my-data> get Orders where user = 5
There is no collection Orders. Did you mean orders?
my-data> get odesr
There is no collection odesr.
my-data> get sorders
There is no collection sorders. Did you mean orders?
my-data> drop order forever
There is no collection order. Did you mean orders?
my-data> insert hashes hash = 0x0aff
Say which file: from ...
my-data> insert hashes hash = 0x0aff, size = 5 from C:/beach.jpg
Files only have hash.
my-data> insert hashes hash = abc from C:/beach.jpg
hash is bytes like 0x0aff, so abc does not fit.
my-data> insert hashes hash = 0x0AFF from C:/beach.jpg
saved
my-data> insert hashes hash = 0x0aff from C:/none
There is one already with hash = 0x0aff. To replace it, delete it first.
my-data> update hashes where hash = 0x0aff set size = 5
A file cannot be changed. Delete it and insert the new one.
my-data> get hashes to C:/new
Say which one: where hash = ...
my-data> get hashes where hash = 0x01 to C:/new
There is none with hash = 0x01.
my-data> get hashes
hash     size
0x0aff      5
my-data> show collections
collection   partition key   id                holds
hashes       -               hash bytes        files
orders       user            order_id number   objects
users        -               name              objects
my-data> insert users name = \"a\u{1b}[2J\"
saved
my-data> delete users where name = \"a\u{1b}[2Jb\"
There is none with name = a\\u001b[2Jb.
my-data> get a\u{1b}[2J
There is no collection a\\u001b[2J.
my-data> insert users name = \"a\u{1b}[2J\"
There is one already with name = a\\u001b[2J. To change it, use update.
my-data>  ;
my-data> 
my-data> QUIT;
",
    );
    assert!(!folder.join("new").exists());
}

#[test]
fn a_transaction_ends_in_many_ways() {
    let folder = folder("transactions");
    files::write(folder.join("beach.jpg"), b"photo").unwrap();
    session(
        &folder,
        "\
my-data> create orders with partition key = user, id = order_id number
created orders
my-data> create photos for files with partition key = user, id = name
created photos
my-data> create numbers with id = user number
created numbers
my-data> create users with id = name
created users
my-data> commit
commit needs a begin before it.
my-data> rollback
rollback needs a begin before it.
my-data> begin
Changes are saved with commit, or dropped with rollback.
my-data> begin
This has to wait until commit or rollback.
my-data> create more with id = name
This has to wait until commit or rollback.
my-data> drop orders forever
This has to wait until commit or rollback.
my-data> compact
This has to wait until commit or rollback.
my-data> commit
saved
my-data> begin
Changes are saved with commit, or dropped with rollback.
my-data> insert orders user = 5, order_id = 1
noted, not saved yet
my-data> insert orders user = 5, order_id = 1
The one with user = 5, order_id = 1 was changed since begin already. Write commit first.
my-data> delete orders where user = 5, order_id = 1
There is none with user = 5, order_id = 1.
my-data> insert photos user = 5, name = beach.jpg from C:/beach.jpg
noted, not saved yet
my-data> insert photos user = 5, name = beach.jpg from C:/nobody-looks-for-this.jpg
The one with user = 5, name = beach.jpg was changed since begin already. Write commit first.
my-data> insert users name = 5
noted, not saved yet
my-data> insert users name = 6
Between begin and commit, everything needs the same partition key. It was 5, not 6.
my-data> insert numbers user = 5
Between begin and commit, everything needs the same partition key. It was \"5\", not 5.
my-data> gett
I do not know gett. Try help.
my-data> get orders
Nothing in it yet.
my-data> get photos
Nothing in it yet.
my-data> commit
saved
my-data> get orders
user   order_id
5             1
my-data> get photos
user   name        size
5      beach.jpg      5
my-data> get users
name
5
my-data> begin
Changes are saved with commit, or dropped with rollback.
my-data> insert orders user = 5, order_id = 1
There is one already with user = 5, order_id = 1. To change it, use update.
my-data> delete orders where user = 5, order_id = 1
noted, not saved yet
my-data> update orders where user = 5, order_id = 1 set price = 7
The one with user = 5, order_id = 1 was changed since begin already. Write commit first.
my-data> rollback
nothing was changed
my-data> begin
Changes are saved with commit, or dropped with rollback.
my-data> delete orders where user = 5, order_id = 1
noted, not saved yet
my-data> quit
Nothing since begin was saved, because commit is missing.
",
    );
    // The end of the input is the same.
    let said = typed(&folder, "begin\ninsert users name = 6\n", false);
    assert!(said.ends_with("my-data> Nothing since begin was saved, because commit is missing.\n"));
    let said = typed(&folder, "get orders\nget users", false);
    let expected = "my-data> user   order_id\n5             1\nmy-data> name\n5\nmy-data> ";
    assert_eq!(said, format!("{BEGIN}{expected}"));
}

/// The rows from this number to that one, with their header.
fn page(from: usize, to: usize) -> String {
    let rows = (from..=to).map(|id| format!("\n{id:>4}"));
    format!("  id{}\n", rows.collect::<String>())
}

/// After 100 rows, somebody who types is asked whether more should come.
#[test]
fn a_person_reads_one_page_after_the_other() {
    let folder = folder("pages");
    let insert = |ids: std::ops::RangeInclusive<usize>| {
        let lines = ids.map(|id| format!("insert numbers all = x, id = {}\n", 1000 + id));
        lines.collect::<String>()
    };
    let begin = "create numbers with partition key = all, id = id number\n".to_owned();
    typed(&folder, &(begin + &insert(1..=99)), false);
    let question = "Enter shows more, any other word stops.\n";
    let page = |from: usize, to: usize| {
        page(1000 + from, 1000 + to)
            .replace("\n", "\nx     ")
            .replace("  id", "all     id")
    };
    let page = |from, to| page(from, to).trim_end_matches("x     ").to_owned();
    let get = |typed_later: &str, is_json| {
        let said = typed(
            &folder,
            &format!("get numbers where all = x\n{typed_later}"),
            is_json,
        );
        let said = said
            .strip_prefix(BEGIN)
            .unwrap()
            .strip_prefix("my-data> ")
            .unwrap();
        said.to_owned()
    };
    assert_eq!(get("", false), page(1, 99) + "my-data> ");
    // The last page is full, so there is nothing to ask.
    typed(&folder, &insert(100..=100), false);
    assert_eq!(get("", false), page(1, 100) + "my-data> ");

    typed(&folder, &insert(101..=201), false);
    let first = page(1, 100) + question;
    let second = page(101, 200) + question;
    for (typed_later, expected) in [
        (
            "\n\n",
            first.clone() + &second + &page(201, 201) + "my-data> ",
        ),
        (
            "\n  \r\nquit\n",
            first.clone() + &second + &page(201, 201) + "my-data> ",
        ),
        ("\nq\n", first.clone() + &second + "my-data> "),
        (
            "no\nshow tables\n",
            first.clone() + "my-data> There are show collections and show status.\nmy-data> ",
        ),
        ("", first.clone() + "my-data> "),
    ] {
        assert_eq!(get(typed_later, false), expected, "{typed_later:?}");
    }
    let rows = |from, to| {
        let rows = (from..=to).map(|id| format!("{{\"all\": \"x\", \"id\": {}}}\n", 1000 + id));
        rows.collect::<String>()
    };
    assert_eq!(
        get("\nq\n", true),
        rows(1, 100) + question + &rows(101, 200) + question + "my-data> "
    );
}

#[test]
fn letters_are_counted() {
    for (one, other, apart) in [
        ("", "", 0),
        ("orders", "orders", 0),
        ("order", "orders", 1),
        ("orders", "order", 1),
        ("odrers", "orders", 2),
        ("orders", "", 6),
        ("", "orders", 6),
        ("kitten", "sitting", 3),
        ("größe", "grösse", 2),
    ] {
        assert_eq!(letters_apart(one, other), apart, "{one} {other}");
    }
}
