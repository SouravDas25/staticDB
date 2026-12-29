//! Tests that run the real program.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde::{Deserialize, Serialize};
use staticdb::{Database, Error, Folder, KeyType, Options, Record};

/// An empty folder for one test.
fn folder(name: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if folder.exists() {
        fs::remove_dir_all(&folder).unwrap();
    }
    fs::create_dir_all(&folder).unwrap();
    folder
}

/// Runs the program in this folder, and types this. Gives what it says, or the problem if it fails.
fn typed(folder: &Path, words: &[&str], input: &str) -> Result<String, String> {
    let mut program = Command::new(env!("CARGO_BIN_EXE_staticdb"));
    program.current_dir(folder).args(words);
    let pipes = program.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = pipes.stderr(Stdio::piped()).spawn().unwrap();
    // It may have ended already.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let Output {
        status,
        stdout,
        stderr,
    } = child.wait_with_output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap().trim_end().to_owned();
    match status.success() {
        true => {
            assert_eq!(text(stderr), "");
            Ok(text(stdout))
        }
        false => Err(text(stderr)),
    }
}

fn run(folder: &Path, line: &str) -> Result<String, String> {
    let words: Vec<_> = line.split(' ').collect();
    typed(folder, &words, "")
}

fn has(problem: Result<String, String>, part: &str) {
    let problem = problem.unwrap_err();
    assert!(problem.contains(part), "{problem}");
}

const ORDER: &str = r#"{"user": "user 1", "id": "order-17", "price": 50}"#;

#[test]
fn a_database_is_only_made_if_somebody_says_so() {
    let folder = folder("new");
    for line in ["db", "db collections", "db gett orders a"] {
        has(run(&folder, line), "there is no database in db");
    }
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    assert_eq!(run(&folder, "db new").unwrap(), "made a new database");
    has(run(&folder, "db new"), "there is a database in db already");
    has(
        run(&folder, "other db new"),
        "there is a database in db already",
    );
    has(
        run(&folder, "db gett orders a"),
        "there is no database in gett",
    );
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
    let none = "there are no collections yet";
    assert_eq!(run(&folder, "db collections").unwrap(), none);
    for words in [&[][..], &["help"], &["--help"], &["db", "help"]] {
        assert!(typed(&folder, words, "").unwrap().contains("compact"));
    }
}

#[test]
fn commands_come_from_the_command_line_or_one_after_the_other() {
    let folder = folder("commands");
    run(&folder, "db new").unwrap();
    let script = format!(
        "create orders partition-key\n\ncreate photos\r\nput orders \"user 1\" order-17 {ORDER}\n\
         get orders \"user 1\" order-17\ncollections"
    );
    let said = typed(&folder, &["db"], &script).unwrap();
    let list = "orders: a partition key and a key\nphotos: a key";
    let expected = format!("created\ncreated\nsaved\n{ORDER}\n{list}");
    assert_eq!(said, expected);

    let address = ["db", "get", "orders", "user 1", "order-17"];
    assert_eq!(typed(&folder, &address, "").unwrap(), ORDER);
    let new = ORDER.replace("50", "60");
    let put = ["db", "put", "orders", "user 1", "order-17"];
    typed(&folder, &[&put[..], &[&new]].concat(), "").unwrap();
    assert_eq!(typed(&folder, &address, "").unwrap(), new);
    let lines = ORDER.replace(", ", ",\n");
    typed(&folder, &[&put[..], &["-"]].concat(), &lines).unwrap();
    assert_eq!(typed(&folder, &address, "").unwrap(), ORDER);

    // The first problem ends it, and nothing after it is done.
    let script = "delete orders \"user 1\" order-17\ndelete orders a\ndrop orders forever\n";
    let problem = "line 2: an address in orders is a partition key and a key";
    assert_eq!(typed(&folder, &["db"], script).unwrap_err(), problem);
    assert_eq!(run(&folder, "db collections").unwrap(), list);
    has(
        typed(&folder, &address, ""),
        "there is nothing at this address",
    );
    has(
        typed(&folder, &["db"], "get orders \"user"),
        "line 1: the second \" is missing",
    );
    assert_eq!(typed(&folder, &["db"], "quit\nwrong").unwrap(), "");
}

#[test]
fn what_makes_no_sense_changes_nothing() {
    let folder = folder("wrong");
    run(&folder, "db new").unwrap();
    run(&folder, "db create orders").unwrap();
    run(&folder, r#"db put orders a {"id":"a"}"#).unwrap();
    for (line, part) in [
        (
            r#"db put orders a {"id":"b"}"#,
            r#"no field of the object is "a""#,
        ),
        (
            r#"db put orders 5 {"id":5}"#,
            r#"no field of the object is "5""#,
        ),
        (r#"db put orders a {"id":"a""#, "not an object in JSON"),
        ("db put orders a", "an address in orders is a key"),
        (
            r#"db put orders a b {"id":"a"}"#,
            "an address in orders is a key",
        ),
        (r#"db put none a {"id":"a"}"#, "there is no collection none"),
        (
            "db put",
            "it has to be: put <collection> <address> <object>",
        ),
        ("db get orders b", "there is nothing at this address"),
        ("db drop orders", "write: drop orders forever"),
        ("db drop none", "there is no collection none"),
        ("db drop none forever", "there is no collection none"),
        ("db create orders partition-key", "kind of keys"),
        ("db stores now", "it has to be: stores"),
    ] {
        has(run(&folder, line), part);
    }
    has(
        typed(&folder, &["db"], "gett orders a"),
        "there is no such command",
    );
    assert_eq!(run(&folder, "db get orders a").unwrap(), r#"{"id": "a"}"#);
    assert_eq!(run(&folder, "db drop orders forever").unwrap(), "deleted");
    has(
        run(&folder, "db get orders a"),
        "there is no collection orders",
    );
}

#[test]
fn files_are_copied_in_and_out() {
    let folder = folder("files");
    run(&folder, "db new").unwrap();
    run(&folder, "db create photos").unwrap();
    // More than what is shown, and more than fits in one buffer.
    let large: Vec<u8> = (0..17_000_001_u32).map(|at| (at % 251) as u8).collect();
    for (name, bytes) in [
        ("empty", &b""[..]),
        ("small", b"\x89PNG"),
        ("large", &large),
    ] {
        fs::write(folder.join(name), bytes).unwrap();
        assert_eq!(
            run(&folder, &format!("db upload photos a {name}")).unwrap(),
            "saved"
        );
        let shown = run(&folder, "db get photos a").unwrap();
        let expected = match bytes.len() {
            size if size > 16 << 20 => format!("{size} bytes are too much to show"),
            size => format!("a file with {size} bytes"),
        };
        assert!(shown.starts_with(&expected), "{shown}");
        assert_eq!(
            run(&folder, &format!("db download photos a {name}.new")).unwrap(),
            "saved"
        );
        assert!(fs::read(folder.join(format!("{name}.new"))).unwrap() == bytes);
    }
    has(run(&folder, "db download photos a small"), "small: ");
    assert_eq!(fs::read(folder.join("small")).unwrap(), b"\x89PNG");
    has(
        run(&folder, "db download photos b nothing"),
        "there is nothing at this address",
    );
    assert!(!folder.join("nothing").exists());
    has(run(&folder, "db upload photos a none"), "none: ");
    has(
        run(&folder, "db upload photos a b small"),
        "an address in photos is a key",
    );
    assert_eq!(run(&folder, "db delete photos a").unwrap(), "deleted");
    has(
        run(&folder, "db get photos a"),
        "there is nothing at this address",
    );
}

/// A download that fails in the middle leaves nothing behind that looks like the whole file.
#[test]
fn a_damaged_file_is_not_copied_out() {
    let folder = folder("damaged");
    run(&folder, "db new").unwrap();
    run(&folder, "db create photos").unwrap();
    let mark = b"a place to find again";
    let mut large = vec![7; 3_000_000];
    large[2_000_000..][..mark.len()].copy_from_slice(mark);
    fs::write(folder.join("large"), &large).unwrap();
    run(&folder, "db upload photos a large").unwrap();
    let pages = folder.join("db/pages.dat");
    let mut bytes = fs::read(&pages).unwrap();
    let at = bytes.windows(mark.len()).position(|part| part == mark);
    bytes[at.unwrap()] ^= 1;
    fs::write(&pages, bytes).unwrap();
    has(run(&folder, "db download photos a new"), "damaged");
    assert!(!folder.join("new").exists());
}

/// Collections that the shell creates have these keys.
#[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
struct Note {
    #[partition_key]
    partition_key: String,
    #[id]
    key: String,
    price: u32,
}

/// Runs this with an open database.
fn program(folders: &[PathBuf], work: impl AsyncFnOnce(&Database)) {
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    runtime.unwrap().block_on(async {
        let folders = folders.iter().map(Folder::new);
        let database = Database::open_with(folders, Options::default());
        let database = database.await.unwrap();
        work(&database).await;
        database.close().await;
    });
}

/// Programs and the shell use the same objects, but not at the same time.
#[test]
fn programs_read_what_the_shell_has_saved() {
    let folder = folder("programs");
    let folders = ["one", "two"].map(|name| folder.join(name));
    run(&folder, "one two new").unwrap();
    run(&folder, "one two create notes partition-key").unwrap();
    has(run(&folder, "one collections"), "missing");
    let note = r#"{"partition_key": "user 1", "key": "note-17", "price": 50}"#;
    let put = ["one", "two", "put", "notes", "user 1", "note-17", note];
    typed(&folder, &put, "").unwrap();

    program(&folders, async |database| {
        let notes = database.collection::<Note>("notes").await.unwrap();
        let note = notes.get(("user 1", "note-17")).await.unwrap().unwrap();
        let (partition_key, key) = ("user 1".to_owned(), "note-17".to_owned());
        let expected = Note {
            partition_key,
            key,
            price: 50,
        };
        assert_eq!(note, expected);
        let key = "note-18".to_owned();
        notes.insert(&Note { key, ..note }).await.unwrap();
        has(run(&folder, "one two collections"), "another program");
    });
    let get = ["one", "two", "get", "notes", "user 1", "note-18"];
    let expected = note.replace("17", "18");
    assert_eq!(typed(&folder, &get, "").unwrap(), expected);

    assert_eq!(run(&folder, "one two compact").unwrap(), "done");
    let stores = run(&folder, "one two stores").unwrap();
    let stores: Vec<_> = stores.lines().collect();
    assert!(stores[0].starts_with("store 1: 0.0 of "), "{stores:?}");
    assert!(stores[1].starts_with("store 2: 0.0 of "), "{stores:?}");
    assert_eq!(stores.len(), 2);
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
struct Order {
    #[partition_key]
    user: String,
    #[id]
    order_id: i64,
    price: u32,
}

/// The shell can read and change what programs have made, whatever types the keys have.
#[test]
fn keys_do_not_have_to_be_text() {
    let folder = folder("numbers");
    let folders = [folder.join("db")];
    let order = |order_id, price| Order {
        user: "user1".to_owned(),
        order_id,
        price,
    };
    program(&folders, async |database| {
        let orders = database.collection("orders").await.unwrap();
        orders.insert(&order(17, 50)).await.unwrap();
        orders.insert(&order(-5, 50)).await.unwrap();
        let hashes = database.files("hashes", ("hash", KeyType::Bytes)).await;
        let hashes = hashes.unwrap();
        hashes.insert(b"abc", &b"file"[..], None).await.unwrap();
    });
    let list = "hashes: a key\norders: a partition key and a key";
    assert_eq!(run(&folder, "db collections").unwrap(), list);
    let json = r#"{"user": "user1", "order_id": 17, "price": 50}"#;
    assert_eq!(run(&folder, "db get orders user1 17").unwrap(), json);
    let put = ["db", "put", "orders", "user1", "17"];
    let new = json.replace("50", "60");
    typed(&folder, &[&put[..], &[&new]].concat(), "").unwrap();
    assert_eq!(run(&folder, "db get orders user1 17").unwrap(), new);
    for wrong in [json.replace("17", "18"), json.replace("17", "\"17\"")] {
        let result = typed(&folder, &[&put[..], &[&wrong]].concat(), "");
        has(result, "no field of the object is 17,");
    }
    for word in ["order-17", "1.5", "", "9223372036854775808"] {
        let get = ["db", "get", "orders", "user1", word];
        let problem = format!("{word} is not a whole number");
        assert_eq!(typed(&folder, &get, "").unwrap_err(), problem);
    }
    has(run(&folder, "db get orders user1 18"), "there is nothing");
    assert_eq!(
        run(&folder, "db delete orders user1 -5").unwrap(),
        "deleted"
    );
    has(run(&folder, "db get orders user1 -5"), "there is nothing");
    let file = run(&folder, "db get hashes abc").unwrap();
    assert!(file.starts_with("a file with 4 bytes"), "{file}");
    let hash = r#"db put hashes def {"hash":"def"}"#;
    assert_eq!(run(&folder, hash).unwrap(), "saved");
    // What the shell creates is not for these structs.
    run(&folder, "db create others partition-key").unwrap();

    program(&folders, async |database| {
        let orders = database.collection::<Order>("orders").await.unwrap();
        let mut all = orders.list("user1").unwrap();
        assert_eq!(all.next().await.unwrap(), Some(order(17, 60)));
        assert_eq!(all.next().await.unwrap(), None);
        let others = database.collection::<Order>("others").await;
        assert!(matches!(others, Err(Error::Invalid(_))));
    });
}
