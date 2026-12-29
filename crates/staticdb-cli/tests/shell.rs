//! Tests that run the real program. What a person sees who types is tested in `src/shell/tests.rs`.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rmpv::Value;
use serde::{Deserialize, Serialize};
use staticdb::{Database, Error, Folder, Options, Record};
use staticdb_store::Changes;

/// An empty folder for one test.
fn folder(name: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if folder.exists() {
        fs::remove_dir_all(&folder).unwrap();
    }
    fs::create_dir_all(&folder).unwrap();
    folder
}

/// What the program said, and the problem if it failed.
#[derive(Debug)]
struct Said {
    answers: String,
    problem: Option<String>,
}

/// Runs the program in this folder with these words and this input.
fn start(folder: &Path, words: &[&str], input: &[u8]) -> Said {
    let mut program = Command::new(env!("CARGO_BIN_EXE_staticdb"));
    program.current_dir(folder).args(words);
    let pipes = program.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = pipes.stderr(Stdio::piped()).spawn().unwrap();
    let (mut stdin, input) = (child.stdin.take().unwrap(), input.to_owned());
    // It may have ended already.
    thread::spawn(move || stdin.write_all(&input));
    let (mut stdout, mut stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let read = |pipe: &mut dyn Read| {
        let mut text = String::new();
        pipe.read_to_string(&mut text).unwrap();
        text
    };
    let answers = thread::spawn(move || read(&mut stdout));
    let problem = thread::spawn(move || read(&mut stderr));
    // This is far more than it needs. If it never ended, the test would not either.
    let end = Instant::now() + Duration::from_secs(300);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > end {
            child.kill().unwrap();
            panic!("{words:?} does not end");
        }
        thread::sleep(Duration::from_millis(2));
    };
    let (answers, problem) = (answers.join().unwrap(), problem.join().unwrap());
    assert_eq!(status.success(), problem.is_empty(), "{problem}");
    let problem = (!status.success()).then(|| problem.trim_end().to_owned());
    Said { answers, problem }
}

/// The answers to these sentences in a file. There is no problem.
fn file(folder: &Path, sentences: &str) -> String {
    let said = start(folder, &["db"], sentences.as_bytes());
    assert_eq!(said.problem, None, "{}", said.answers);
    said.answers
}

/// The answer to one sentence on the command line, in double quotes.
fn say(folder: &Path, sentence: &str) -> String {
    let said = start(folder, &["db", sentence], b"");
    assert_eq!(said.problem, None, "{sentence}");
    said.answers.trim_end().to_owned()
}

/// The problem with one sentence.
fn problem(folder: &Path, sentence: &str) -> String {
    let said = start(folder, &["db", sentence], b"");
    assert_eq!(said.answers, "", "{sentence}");
    said.problem.expect(sentence)
}

/// The answer in JSON, one object in each line.
fn json(folder: &Path, sentence: &str) -> Vec<serde_json::Value> {
    let said = start(folder, &["db", "--json", sentence], b"");
    assert_eq!(said.problem, None, "{sentence}");
    let lines = said.answers.lines();
    lines
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn new(name: &str) -> PathBuf {
    let folder = folder(name);
    assert_eq!(say(&folder, "new"), "made a new database");
    folder
}

#[test]
fn a_database_is_only_made_if_somebody_says_so() {
    let folder = folder("new");
    for words in [
        &["db"][..],
        &["db", "show collections"],
        &["db", "gett orders"],
        &["db", "--json"],
    ] {
        let problem = start(&folder, words, b"").problem.unwrap();
        assert!(
            problem.starts_with("There is no database in db,"),
            "{problem}"
        );
    }
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    assert_eq!(say(&folder, "new"), "made a new database");
    assert_eq!(
        problem(&folder, "new"),
        "There is a database in db already."
    );
    let said = start(&folder, &["other", "db", "new"], b"");
    assert_eq!(said.problem.unwrap(), "There is a database in db already.");
    let said = problem(&folder, "gett orders");
    let expected = "There is no database in gett orders, and it is not a command either. \
                    To make a database: staticdb <folder>... new";
    assert_eq!(said, expected);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
    assert_eq!(
        say(&folder, "show collections"),
        "There are no collections yet."
    );
    assert!(json(&folder, "show collections").is_empty());
    for words in [
        &[][..],
        &["help"],
        &["--help"],
        &["db", "help"],
        &["none", "help"],
        &["get orders"],
    ] {
        let said = start(&folder, words, b"");
        assert!(said.answers.contains("drop orders forever"), "{words:?}");
        assert_eq!(said.problem, None);
    }
}

#[test]
fn a_config_file_has_the_folders_and_their_limits() {
    let folder = folder("config");
    let config = "folders = [\n{ path = \"one\", limit = \"5 GB\" },\n{ path = \"two\", limit = \"6 GB\" },\n]";
    fs::write(folder.join("shop.toml"), config).unwrap();
    let run = |sentence| start(&folder, &["shop.toml", sentence], b"");
    let said = run("show status").problem.unwrap();
    let expected = "There is no database in one. To make it: staticdb shop.toml new";
    assert_eq!(said, expected);
    assert_eq!(run("new").answers, "made a new database\n");
    let said = run("new").problem.unwrap();
    assert_eq!(said, "There is a database in one already.");
    let status = run("show status").answers;
    let limits = status
        .lines()
        .skip(1)
        .map(|line| line.split_whitespace().nth(3).unwrap());
    assert_eq!(limits.collect::<Vec<_>>(), ["5.0", "6.0"]);

    let said = start(&folder, &["shop.toml", "three", "new"], b"");
    assert!(
        said.problem
            .unwrap()
            .starts_with("a config file is opened alone")
    );
    let said = start(&folder, &["shpo.toml", "new"], b"").problem.unwrap();
    assert!(said.starts_with("shpo.toml could not be read: "), "{said}");
    fs::write(folder.join("shop.toml"), config.replace("6 GB", "6")).unwrap();
    let said = run("show status").problem.unwrap();
    assert!(said.starts_with("shop.toml, line 3: "), "{said}");
    // Nothing else was made.
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 3);

    let one = "folders = [{ path = \"one\" }]";
    fs::write(folder.join("shop.toml"), one).unwrap();
    assert_eq!(run("show status").problem.unwrap(), "store 2 is missing");
    let one = format!("without_missing = true\n{one}");
    fs::write(folder.join("shop.toml"), one).unwrap();
    // The names of the columns, and the store that is left.
    assert_eq!(run("show status").answers.lines().count(), 2);
}

#[test]
fn sentences_come_from_the_command_line_or_from_a_file() {
    let folder = new("sentences");
    // PowerShell writes a mark at the beginning, and Windows ends lines in its own way.
    let said = file(
        &folder,
        "\u{feff}create orders with partition key = user, id = order_id number\r\n\n  ;\r\n\
         insert orders user = user1, order_id = 17, price = 50, paid = false;\n\
         insert orders user = user1, order_id = 16, price = 20, paid = true\n\
         get orders where user = user1\n\
         get orders where user = user1, order_id = 17\n\
         update orders where user = user1, order_id = 17 set price = 60\n\
         delete orders where user = user1, order_id = 16\n\
         begin\n\
         insert orders user = user1, order_id = 18, price = 20\n\
         commit\n\
         get orders",
    );
    let expected = "\
created orders
saved
saved
user    order_id   price   paid
user1         16      20   true
user1         17      50   false
user      user1
order_id  17
price     50
paid      false
changed: price = 60
deleted
Changes are saved with commit, or dropped with rollback.
noted, not saved yet
saved
user    order_id   price   paid
user1         17      60   false
user1         18      20
";
    assert_eq!(said, expected);

    // One sentence can also be many words, as long as nothing takes the commas out.
    let sentence = "get orders where user = user1, order_id = 18";
    let expected = "user      user1\norder_id  18\nprice     20";
    assert_eq!(say(&folder, sentence), expected);
    let words = |words: &str| start(&folder, &words.split(' ').collect::<Vec<_>>(), b"");
    let said = words(&format!("db {sentence}"));
    assert_eq!((said.answers.trim_end(), said.problem), (expected, None));
    let hint = " On the command line of the computer, the whole sentence needs double quotes, \
                because PowerShell takes the commas out.";
    let without = sentence.replace(',', "");
    let expected = "Write a comma before order_id.";
    assert_eq!(problem(&folder, &without), expected);
    let said = words(&format!("db {without}")).problem.unwrap();
    assert_eq!(said, expected.to_owned() + hint);
    let said = start(
        &folder,
        &["db", "get", "orders", "where", "user", "=", "Anna B"],
        b"",
    );
    let expected = "I did not expect B. What has spaces needs quotes.";
    assert_eq!(said.problem.unwrap(), expected.to_owned() + hint);
}

#[test]
fn a_file_of_sentences_ends_at_the_first_problem() {
    let folder = new("first problem");
    let fails = |sentences: &str, answers: &str, problem: &str| {
        let said = start(&folder, &["db"], sentences.as_bytes());
        assert_eq!(said.answers, answers);
        assert_eq!(said.problem.unwrap(), problem);
    };
    file(
        &folder,
        "create users with id = name\ninsert users name = Anna",
    );
    let none = "There is none with name = Ben.";
    let sentences =
        "delete users where name = Anna\n\ndelete users where name = Ben\ndrop users forever";
    fails(sentences, "deleted\n", &format!("line 3: {none}"));
    assert_eq!(say(&folder, "get users"), "Nothing in it yet.");
    fails(
        "get users where name = 'Anna",
        "",
        "line 1: The second ' is missing.",
    );
    fails(
        "\u{feff}\r\ngett users",
        "",
        "line 2: I do not know gett. Try help.",
    );
    assert_eq!(file(&folder, "quit\nwrong"), "");
    assert_eq!(say(&folder, "quit"), "");

    // Nothing of a transaction is saved without `commit`.
    let lost = "Nothing since begin was saved, because commit is missing.";
    let begin = "Changes are saved with commit, or dropped with rollback.\n";
    let noted = format!("{begin}noted, not saved yet\n");
    let insert = "begin\ninsert users name = Carl\n";
    fails(insert, &noted, lost);
    fails(&format!("{insert}quit\ncommit"), &noted, lost);
    let sentences = format!("{insert}delete users where name = Carl\ncommit");
    fails(
        &sentences,
        &noted,
        &format!("line 3: There is none with name = Carl. {lost}"),
    );
    let said = start(&folder, &["db", "begin"], b"");
    assert_eq!(
        (&*said.answers, said.problem.as_deref()),
        (begin, Some(lost))
    );
    assert_eq!(say(&folder, "get users"), "Nothing in it yet.");
    file(&folder, &format!("{insert}commit"));
    assert_eq!(say(&folder, "get users"), "name\nCarl");
    file(&folder, "begin\ndelete users where name = Carl\nrollback");
    assert_eq!(say(&folder, "get users"), "name\nCarl");
}

#[test]
fn files_are_copied_in_and_out() {
    let folder = new("files");
    say(&folder, "create photos for files with id = name");
    // More than fits into all buffers of one stream.
    let large: Vec<u8> = (0..17_000_001_u32).map(|at| (at % 251) as u8).collect();
    let all = [
        ("empty", &b""[..]),
        ("small", b"\x89PNG"),
        ("the large one", &large),
    ];
    for (name, bytes) in all {
        fs::write(folder.join(name), bytes).unwrap();
        let insert = format!("insert photos name = '{name}' from '{name}'");
        assert_eq!(say(&folder, &insert), "saved");
        let shown = say(&folder, &format!("get photos where name = '{name}'"));
        assert_eq!(shown, format!("name  {name}\nsize  {}", bytes.len()));
        let copy = format!("get photos where name = '{name}' to '{name}.new'");
        assert_eq!(say(&folder, &copy), format!("copied to {name}.new"));
        assert!(fs::read(folder.join(format!("{name}.new"))).unwrap() == bytes);

        // Nothing is ever replaced, neither here nor there.
        fs::write(folder.join(name), "other").unwrap();
        let expected =
            format!("There is one already with name = {name}. To replace it, delete it first.");
        assert_eq!(problem(&folder, &insert), expected);
        let problem = problem(
            &folder,
            &format!("get photos where name = '{name}' to '{name}'"),
        );
        assert_eq!(problem, format!("There is a file {name} already."));
        assert_eq!(fs::read(folder.join(name)).unwrap(), b"other");
    }
    let list = say(&folder, "get photos");
    let mut list: Vec<_> = list.lines().collect();
    assert_eq!(list.remove(0), "name                size");
    list.sort_unstable();
    let expected = [
        "empty                  0",
        "small                  4",
        "the large one   17000001",
    ];
    assert_eq!(list, expected);

    let missing = problem(&folder, "get photos where name = none to new");
    assert_eq!(missing, "There is none with name = none.");
    assert!(!folder.join("new").exists());
    let missing = problem(&folder, "insert photos name = new from none");
    assert_eq!(missing, "There is no file none.");
    let no_folder = problem(&folder, "get photos where name = small to no/new");
    assert_eq!(no_folder, "The folder of no/new does not exist.");
    assert_eq!(
        say(&folder, "get photos where name = new"),
        "Nothing found."
    );
    assert!(json(&folder, "get photos where name = new").is_empty());
    let expected = serde_json::json!({"name": "small", "size": 4});
    assert_eq!(json(&folder, "get photos where name = small"), [expected]);
    assert_eq!(say(&folder, "delete photos where name = small"), "deleted");
    assert_eq!(
        say(&folder, "get photos where name = small"),
        "Nothing found."
    );

    // In a transaction, they belong to it like everything else.
    fs::write(folder.join("large"), &large).unwrap();
    file(&folder, "create notes with id = name");
    let changes = "begin\ninsert photos name = a from large\ninsert notes name = a, size = 1\n";
    file(&folder, &format!("{changes}rollback"));
    assert_eq!(say(&folder, "get photos where name = a"), "Nothing found.");
    file(&folder, &format!("{changes}commit"));
    assert_eq!(say(&folder, "get notes where name = a"), "name  a\nsize  1");
    say(&folder, "get photos where name = a to a");
    assert!(fs::read(folder.join("a")).unwrap() == large);
}

/// Changes one bit wherever this is on the disk. After merging, there can be an old copy of it.
fn damage(folder: &Path, mark: &[u8]) {
    let pages = folder.join("db/pages.dat");
    let mut bytes = fs::read(&pages).unwrap();
    let found = bytes.windows(mark.len()).enumerate();
    let found: Vec<_> = found.filter(|(_, part)| *part == mark).collect();
    let places: Vec<_> = found.into_iter().map(|(at, _)| at).collect();
    assert!(!places.is_empty(), "it is not on the disk");
    for at in places {
        bytes[at] ^= 1;
    }
    fs::write(&pages, bytes).unwrap();
}

/// A copy that fails in the middle leaves nothing behind that looks like the whole file.
#[test]
fn a_damaged_file_is_not_copied_out() {
    let folder = new("damaged");
    say(&folder, "create photos for files with id = name");
    let mark = b"a place to find again";
    let mut large = vec![7; 3_000_000];
    large[2_000_000..][..mark.len()].copy_from_slice(mark);
    fs::write(folder.join("large"), &large).unwrap();
    say(&folder, "insert photos name = a from large");
    damage(&folder, mark);
    let problem = problem(&folder, "get photos where name = a to new");
    assert!(problem.contains("damaged"), "{problem}");
    assert!(!folder.join("new").exists());
}

/// Everything that was read is shown, and then the problem.
#[test]
fn a_list_can_fail_in_the_middle() {
    let folder = new("damaged list");
    let mut sentences =
        "create notes with partition key = user, id = id number\nbegin\n".to_owned();
    for id in 0..1000 {
        let text = format!("note {id} {}", "x".repeat(2000));
        sentences += &format!("insert notes user = a, id = {id}, text = '{text}'\n");
    }
    file(&folder, &(sentences + "commit\ncompact"));
    damage(&folder, b"note 730 ");
    let sentence = "get notes where user = a";
    let said = start(&folder, &["db", sentence], b"");
    let problem = said.problem.unwrap();
    assert!(problem.contains("damaged"), "{problem}");
    let rows: Vec<_> = said
        .answers
        .lines()
        .filter(|line| line.starts_with('a'))
        .collect();
    assert!((300..=730).contains(&rows.len()), "{}", rows.len());
    for (id, row) in rows.iter().enumerate() {
        assert_eq!(row.split_whitespace().nth(1).unwrap(), id.to_string());
    }
    let said = start(&folder, &["db", "--json", sentence], b"");
    assert!(said.problem.unwrap().contains("damaged"));
    assert_eq!(said.answers.lines().count(), rows.len());
}

#[test]
fn lists_have_pages() {
    let folder = new("pages");
    say(
        &folder,
        "create numbers with partition key = all, id = id number",
    );
    let mut count = 0_usize;
    for wanted in [1, 99, 100, 101, 250] {
        let mut sentences = "begin\n".to_owned();
        for id in count..wanted {
            // The fields are not the same on every page.
            let field = if id < 100 { "a = 1" } else { "b = text" };
            sentences += &format!("insert numbers all = x, {field}, id = {}\n", id * 10);
        }
        file(&folder, &(sentences + "commit"));
        count = wanted;

        let said = say(&folder, "get numbers where all = x");
        let pages: Vec<_> = said.split("\n\n").collect();
        assert_eq!(pages.len(), count.div_ceil(100));
        let mut ids = 0..count;
        for (at, page) in pages.iter().enumerate() {
            let (header, rows) = page.split_once('\n').unwrap();
            let on_page: Vec<_> = ids
                .by_ref()
                .take(100)
                .map(|id| (id * 10).to_string())
                .collect();
            let width = on_page.last().unwrap().len().max(2);
            let (name, value) = if at == 0 { ("a", "1") } else { ("b", "text") };
            assert_eq!(header, format!("all   {:>width$}   {name}", "id"));
            let expected = on_page
                .iter()
                .map(|id| format!("x     {id:>width$}   {value}"));
            assert_eq!(
                rows.lines().collect::<Vec<_>>(),
                expected.collect::<Vec<_>>()
            );
        }
        assert_eq!(ids.next(), None);

        // A list of the whole collection has the same, and JSON is not interrupted by anything.
        for sentence in ["get numbers where all = x", "get numbers"] {
            let rows = json(&folder, sentence);
            let ids: Vec<_> = rows.iter().map(|row| row["id"].as_i64().unwrap()).collect();
            assert_eq!(ids, (0..count as i64).map(|id| id * 10).collect::<Vec<_>>());
        }
    }
}

#[test]
fn a_table_can_have_everything_in_it() {
    let folder = new("tables");
    let wide = "wide ".repeat(9);
    let sentences = format!(
        "create notes with partition key = user, id = id number\n\
         insert notes id = 1, city = Dublin, user = a, price = 5\n\
         insert notes user = a, id = 20, price = -1.5, 'the note' = '{wide}'\n\
         insert notes user = a, id = 300, price = null, city = 'Köln 🎉', odd = [1, \"a\"]\n\
         insert notes user = a, id = -4, city = 'a\tb\u{1b}[31m', odd = ' '\n\
         insert notes user = a, id = 5\n"
    );
    file(&folder, &sentences);
    let table = "\
user    id   city             odd        price   the note
a       -4   a\\tb\\u001b[31m
a        1   Dublin                          5
a        5
a       20                                -1.5   wide wide wide wide wide wide wide wide…
a      300   Köln 🎉           [1, \"a\"]    null
";
    assert_eq!(say(&folder, "get notes where user = a") + "\n", table);
    let said = start(&folder, &["db", "--json", "get notes where user = a"], b"");
    let lines = format!(
        "{{\"user\": \"a\", \"id\": -4, \"city\": \"a\\tb\\u001b[31m\", \"odd\": \" \"}}\n\
         {{\"user\": \"a\", \"id\": 1, \"city\": \"Dublin\", \"price\": 5}}\n\
         {{\"user\": \"a\", \"id\": 5}}\n\
         {{\"user\": \"a\", \"id\": 20, \"price\": -1.5, \"the note\": \"{wide}\"}}\n\
         {{\"user\": \"a\", \"id\": 300, \"price\": null, \"city\": \"Köln 🎉\", \"odd\": [1, \"a\"]}}\n"
    );
    assert_eq!(said.answers, lines);
    // A single object is shown completely.
    let one = say(&folder, "get notes where user = a, id = 20");
    assert_eq!(
        one,
        format!(
            "user      a\nid        20\nprice     -1.5\nthe note  {}",
            wide.trim_end()
        )
    );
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Record)]
struct Order {
    #[partition_key]
    user: String,
    #[id]
    order_id: i64,
    price: u32,
}

/// Programs and the command line use the same collections, but not at the same time.
#[test]
fn programs_and_sentences_use_the_same_objects() {
    let folder = folder("programs");
    let folders = ["one", "two"].map(|name| folder.join(name));
    let run = |sentence: &str| start(&folder, &["one", "two", sentence], b"");
    let say = |sentence: &str| {
        let said = run(sentence);
        assert_eq!(said.problem, None);
        said.answers.trim_end().to_owned()
    };
    say("new");
    say("create orders with partition key = user, id = order_id number");
    let said = start(&folder, &["one", "show collections"], b"");
    assert!(said.problem.unwrap().contains("missing"));
    say("insert orders user = 5, order_id = 17, price = 50");

    let order = |order_id, price| Order {
        user: "5".to_owned(),
        order_id,
        price,
    };
    program(&folders, async |database| {
        let orders = database.collection::<Order>("orders").await.unwrap();
        assert_eq!(orders.get(("5", 17)).await.unwrap(), Some(order(17, 50)));
        orders.insert(&order(-5, 20)).await.unwrap();
        assert!(
            run("show collections")
                .problem
                .unwrap()
                .contains("another program")
        );
    });
    say("update orders where user = 5, order_id = -5 set price = 21");
    let list = "user   order_id   price\n5            -5      21\n5            17      50";
    assert_eq!(say("get orders where user = 5"), list);
    say("delete orders where user = 5, order_id = 17");
    program(&folders, async |database| {
        let orders = database.collection::<Order>("orders").await.unwrap();
        let mut all = orders.list("5").unwrap();
        assert_eq!(all.next().await.unwrap(), Some(order(-5, 21)));
        assert_eq!(all.next().await.unwrap(), None);
        // The names and types of the keys have to fit.
        let files = database.files("orders", ("user", "order_id")).await;
        assert!(matches!(files, Err(Error::Invalid(_))));
    });

    assert_eq!(say("compact"), "done");
    let status = say("show status");
    let lines: Vec<Vec<_>> = status
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(lines[0], ["store", "used", "limit", "free", "state"]);
    for (at, line) in lines[1..].iter().enumerate() {
        assert_eq!(line[..3], [&*(at + 1).to_string(), "0.0", "GB"]);
        assert!(
            line[4] == "GB" && line[6] == "GB" && line.len() >= 8,
            "{line:?}"
        );
    }
    assert_eq!(lines.len(), 3);
    let said = start(&folder, &["two", "one", "--json", "show status"], b"");
    for (at, line) in said.answers.lines().enumerate() {
        let status: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(status["store"], at + 1);
        assert!(status["used"].as_u64() < status["limit"].as_u64());
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
struct Reading {
    #[id]
    hash: [u8; 2],
    number: u64,
    exact: f32,
    note: Option<String>,
    inside: Vec<Order>,
}

/// The program finds every field as it was, also those that no sentence can write.
#[test]
fn an_update_keeps_what_it_does_not_change() {
    let folder = new("update");
    let folders = [folder.join("db")];
    let mut reading = Reading {
        hash: [10, 255],
        number: u64::MAX,
        exact: 0.1,
        note: None,
        inside: vec![Order {
            user: "é".to_owned(),
            order_id: -1,
            price: 7,
        }],
    };
    program(&folders, async |database| {
        let readings = database.collection("readings").await.unwrap();
        readings.insert(&reading).await.unwrap();
    });
    let expected = "\
hash    0x0aff
number  18446744073709551615
exact   0.1
note    null
inside  [{\"user\": \"é\", \"order_id\": -1, \"price\": 7}]";
    assert_eq!(say(&folder, "get readings where hash = 0x0aff"), expected);
    say(
        &folder,
        "update readings where hash = 0x0AFF set note = yes",
    );
    reading.note = Some("yes".to_owned());
    program(&folders, async |database| {
        let readings = database.collection::<Reading>("readings").await.unwrap();
        let found = readings.get(&[10, 255]).await.unwrap().unwrap();
        assert_eq!(found, reading);
    });
    // A fraction stays one.
    say(
        &folder,
        "update readings where hash = 0x0aff set exact = 3, number = 5",
    );
    (reading.exact, reading.number) = (3.0, 5);
    program(&folders, async |database| {
        let readings = database.collection::<Reading>("readings").await.unwrap();
        let found = readings.get(&[10, 255]).await.unwrap().unwrap();
        assert_eq!(found, reading);
    });
}

/// Opens the database in `db` without structs. Another program can save anything there.
fn store(folder: &Path, work: impl AsyncFnOnce(&staticdb_store::Database)) {
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    runtime.unwrap().block_on(async {
        let database = staticdb_store::Database::open(folder.join("db"));
        let database = database.await.unwrap();
        work(&database).await;
        database.close().await;
    });
}

/// The same with all that MessagePack has, compared byte by byte.
#[test]
fn an_update_keeps_the_bytes_of_everything_else() {
    let folder = new("bytes");
    say(&folder, "create things with id = kind number");
    let field = |name: &str, value: Value| (Value::from(name), value);
    let mut object = vec![
        field("bytes", Value::Binary(vec![1, 2])),
        field("kind", 5.into()),
        field("f32", Value::F32(0.1)),
        (7.into(), Value::Ext(-1, vec![0; 4])),
        field("price", 50.into()),
        field("last", Value::F64(f64::NAN)),
    ];
    // As deep as it can be to be read again.
    let inside = |inside, _| Value::Array(vec![inside]);
    let deep = (0..509).fold(Value::Nil, inside);
    let deep = vec![field("kind", 6.into()), field("deep", deep)];
    let bytes = |object: &Vec<(Value, Value)>| {
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, &object.clone().into()).unwrap();
        bytes
    };
    store(&folder, async |database| {
        let things = database.collection("things").unwrap();
        for (id, object) in [(5, &object), (6, &deep)] {
            let mut changes = Changes::new();
            changes.set(&things, id, bytes(object)).unwrap();
            database.commit(changes).await.unwrap();
        }
    });

    let update = "update things where kind = 5 set price = 60, new = [1.5]";
    assert_eq!(say(&folder, update), "changed: price = 60, new = [1.5]");
    object[4].1 = 60.into();
    object.push(field("new", Value::Array(vec![1.5.into()])));
    store(&folder, async |database| {
        let things = database.collection("things").unwrap();
        let found = things.get(5).await.unwrap().unwrap();
        assert_eq!(*found, *bytes(&object));
    });
    let update = "update things where kind = 5 set bytes = 0x01";
    let expected = "bytes is bytes, which cannot be changed here.";
    assert_eq!(problem(&folder, update), expected);

    let said = start(&folder, &["db", "--json", "get things where kind = 5"], b"");
    let expected = "{\"kind\": 5, \"bytes\": \"0x0102\", \"f32\": 0.1, \"7\": \"0x00000000\", \
                    \"price\": 60, \"last\": \"NaN\", \"new\": [1.5]}\n";
    assert_eq!(said.answers, expected);
    let (open, close) = ("[".repeat(509), "]".repeat(509));
    let expected = format!("kind  6\ndeep  {open}null{close}");
    assert_eq!(say(&folder, "get things where kind = 6"), expected);
}

#[test]
fn what_is_not_an_object_is_a_problem() {
    let folder = new("not objects");
    say(&folder, "create notes with partition key = user, id = id");
    say(&folder, "insert notes user = a, id = a");
    store(&folder, async |database| {
        let notes = database.collection("notes").unwrap();
        let mut changes = Changes::new();
        changes.set(&notes, ("a", "b"), &b"text"[..]).unwrap();
        database.commit(changes).await.unwrap();
    });
    let expected = "What is saved there is not an object.";
    let sentence = "get notes where user = a, id = b";
    assert_eq!(problem(&folder, sentence), expected);
    let sentence = "update notes where user = a, id = b set c = 1";
    assert_eq!(problem(&folder, sentence), expected);
    // The rows before it are still shown.
    let said = start(&folder, &["db", "get notes where user = a"], b"");
    assert_eq!(said.answers, "user   id\na      a\n");
    assert_eq!(said.problem.unwrap(), expected);
    let sentence = "delete notes where user = a, id = b";
    assert_eq!(say(&folder, sentence), "deleted");
    assert_eq!(
        say(&folder, "get notes where user = a"),
        "user   id\na      a"
    );
}
