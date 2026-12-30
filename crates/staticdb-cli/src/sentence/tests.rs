use super::*;
use crate::shell::HELP;

fn plain(text: &str) -> Given {
    Given {
        text: text.to_owned(),
        is_quoted: false,
    }
}

fn quoted(text: &str) -> Given {
    Given {
        text: text.to_owned(),
        is_quoted: true,
    }
}

fn fields<const N: usize>(fields: [(&str, Given); N]) -> Fields {
    let owned = fields.map(|(name, value)| (name.to_owned(), value));
    owned.into()
}

fn read(line: &str) -> Sentence {
    parse(line, "").unwrap_or_else(|problem| panic!("{line}: {problem}"))
}

fn problem(line: &str) -> String {
    let result = parse(line, "");
    result.expect_err(line).to_string()
}

fn kind(holds: Holds, partition_key: Option<(&str, KeyType)>, id: (&str, KeyType)) -> Kind {
    let field = |(name, ty): (&str, _)| KeyField {
        name: name.into(),
        ty,
    };
    Kind {
        holds,
        partition_key: partition_key.map(field),
        id: field(id),
    }
}

/// What follows the name in `get x where`.
fn keys(line: &str) -> Fields {
    match read(&format!("get x where {line}")) {
        Sentence::Get(_, keys, None) => keys,
        other => panic!("{line}: {other:?}"),
    }
}

#[test]
fn every_kind_of_sentence_is_read() {
    use KeyType::{Bytes, Number, Text};
    let name = |name: &str| name.to_owned();
    let create = |partition_key, id| {
        let kind = kind(Holds::Objects, partition_key, id);
        Sentence::Create(name("orders"), kind)
    };
    let one = || fields([("user", plain("user1")), ("order_id", plain("17"))]);
    let photo = || fields([("user", plain("user1")), ("name", plain("beach.jpg"))]);
    let price = || fields([("price", plain("60"))]);
    let user = Some(("user", Text));
    let files = kind(Holds::Files, user, ("name", Text));
    for (line, expected) in [
        (
            "create orders with partition key = user, id = order_id number",
            create(user, ("order_id", Number)),
        ),
        (
            "create orders with id = order_id number and partition key = user text",
            create(user, ("order_id", Number)),
        ),
        (
            "CREATE orders WITH Partition Key = user BYTES, ID = number number",
            create(Some(("user", Bytes)), ("number", Number)),
        ),
        ("create orders with id = name", create(None, ("name", Text))),
        ("create orders with id=text", create(None, ("text", Text))),
        (
            "create orders with id = \"the id\" bytes;",
            create(None, ("the id", Bytes)),
        ),
        (
            "create photos for files with partition key = user, id = name",
            Sentence::Create(name("photos"), files),
        ),
        (
            "insert orders user = user1, order_id = 17",
            Sentence::Insert(name("orders"), one(), None),
        ),
        (
            "insert photos user = user1, name = beach.jpg from C:/beach.jpg",
            Sentence::Insert(name("photos"), photo(), Some(name("C:/beach.jpg"))),
        ),
        (
            "get orders",
            Sentence::Get(name("orders"), Vec::new(), None),
        ),
        (
            "GET Orders Where user = user1 AND order_id = 17",
            Sentence::Get(name("Orders"), one(), None),
        ),
        (
            r"get photos where user = user1, name = beach.jpg to C:\new\copy.jpg",
            Sentence::Get(name("photos"), photo(), Some(name(r"C:\new\copy.jpg"))),
        ),
        (
            "update orders where user = user1, order_id = 17 set price = 60",
            Sentence::Update(name("orders"), one(), price()),
        ),
        (
            "update orders set price = 60 where user = user1, order_id = 17 ; ",
            Sentence::Update(name("orders"), one(), price()),
        ),
        (
            "update orders where user = user1, order_id = 17",
            Sentence::Update(name("orders"), one(), Vec::new()),
        ),
        (
            "delete orders where user = user1, order_id = 17",
            Sentence::Delete(name("orders"), one()),
        ),
        ("drop orders", Sentence::Drop(name("orders"), false)),
        ("drop orders forever", Sentence::Drop(name("orders"), true)),
        ("drop forever", Sentence::Drop(name("forever"), false)),
        ("begin", Sentence::Begin),
        ("  Commit;", Sentence::Commit),
        ("rollback ;; ", Sentence::Rollback),
        ("show collections", Sentence::ShowCollections),
        ("Show Status", Sentence::ShowStatus),
        ("compact", Sentence::Compact),
        ("help", Sentence::Help),
        ("quit", Sentence::Quit),
    ] {
        assert_eq!(read(line), expected, "{line}");
    }
}

#[test]
fn names_and_values_can_be_almost_anything() {
    // After `=` always comes a value, and before it always a name.
    let words = ["where", "set", "from", "to", "and", "with", "forever"];
    for word in words {
        for value in words {
            let expected = fields([(word, plain(value)), ("x", plain("1"))]);
            assert_eq!(keys(&format!("{word} = {value}, x = 1")), expected);
            assert_eq!(keys(&format!("{word}={value} and x=1")), expected);
            assert_eq!(keys(&format!("{word} = {value}, and x = 1")), expected);
            let expected = fields([("x", plain("1")), (word, plain(value))]);
            assert_eq!(keys(&format!("x = 1, {word} = {value}")), expected);
            assert_eq!(keys(&format!("x = 1 and {word} = {value}")), expected);
        }
        let expected = Sentence::Update(
            word.to_owned(),
            fields([(word, plain("a"))]),
            fields([(word, plain("b"))]),
        );
        let line = format!("update {word} where {word} = a set {word} = b");
        assert_eq!(read(&line), expected);
        let line = format!("update {word} set {word} = b where {word} = a");
        assert_eq!(read(&line), expected);
    }

    for (line, name, value) in [
        ("name = \"Anna B\"", "name", quoted("Anna B")),
        ("name = 'Anna B'", "name", quoted("Anna B")),
        ("name = 'a, b = c; and'", "name", quoted("a, b = c; and")),
        ("name = ''", "name", quoted("")),
        ("name = \"\"", "name", quoted("")),
        ("name = ''''", "name", quoted("'")),
        ("name = 'it''s'", "name", quoted("it's")),
        ("name = \"it's\"", "name", quoted("it's")),
        (r#"name = "say ""hello""""#, "name", quoted("say \"hello\"")),
        ("name = O'Brien", "name", plain("O'Brien")),
        ("name = 5\"", "name", plain("5\"")),
        (r"path = C:\new\table", "path", plain(r"C:\new\table")),
        (r"path = 'C:\my files\'", "path", quoted(r"C:\my files\")),
        ("\"order id\" = 5", "order id", plain("5")),
        ("'it''s, = ' = 5", "it's, = ", plain("5")),
        ("where = where", "where", plain("where")),
        ("zip = \"01234\"", "zip", quoted("01234")),
        ("zip = 01234", "zip", plain("01234")),
        ("a = [1, 2]", "a", plain("[1, 2]")),
        (
            r#"a = {"city": "Dublin, \"x\" = ]}", "b": [{}, "'"]}"#,
            "a",
            plain(r#"{"city": "Dublin, \"x\" = ]}", "b": [{}, "'"]}"#),
        ),
        ("a = b{c}", "a", plain("b{c}")),
        ("a = '{'", "a", quoted("{")),
        ("größe = 'é, 日本 🎉'", "größe", quoted("é, 日本 🎉")),
        ("a\t=\u{a0}\u{3000}b\r\n", "a", plain("b")),
        ("a = {}", "a", plain("{}")),
    ] {
        assert_eq!(keys(line), fields([(name, value)]), "{line}");
        // Something after it does not change it.
        let line = format!("{line}, last = \"x\"");
        let last = keys(&line).pop().unwrap();
        assert_eq!(last, ("last".to_owned(), quoted("x")), "{line}");
    }
    let given = keys("a = [1, {\"b\": 2}]and b=3");
    let expected = [("a", plain("[1, {\"b\": 2}]")), ("b", plain("3"))];
    assert_eq!(given, fields(expected));
}

#[test]
fn a_problem_says_what_is_wrong() {
    let json = "What begins with [ or { has to be JSON, and this is not. In quotes, it is text.";
    let spaces = "What has spaces needs quotes.";
    let types = "There are text, number and bytes.";
    let spaces = |word: &str| format!("I did not expect {word}. {spaces}");
    let types = |word: &str| format!("I did not expect {word}. {types}");
    for (line, expected) in [
        ("gett orders", "I do not know gett. Try help."),
        ("new", "I do not know new. Try help."),
        ("", "A command is missing."),
        ("= 5", "A command is missing."),
        ("get", "The name of a collection is missing."),
        ("get , orders", "The name of a collection is missing."),
        ("drop", "The name of a collection is missing."),
        ("show", "There are show collections and show status."),
        ("show tables", "There are show collections and show status."),
        ("begin now", "I did not expect now."),
        ("get orders 17", "I did not expect 17."),
        ("get orders, users", "I did not expect a comma."),
        ("get orders = 5", "I did not expect =."),
        ("get orders user = user1", "Write where before user."),
        ("delete orders user = user1", "Write where before user."),
        ("delete orders set a = 1", "I did not expect set."),
        ("insert orders", "The name of a field is missing."),
        (
            "insert orders user",
            "After user has to come = and a value.",
        ),
        (
            "get orders where price > 50",
            "After price has to come = and a value.",
        ),
        (
            "get orders where user = user1,",
            "The name of a field is missing.",
        ),
        (
            "get orders where user = user1 and",
            "The name of a field is missing.",
        ),
        ("get orders where user =", "The value of user is missing."),
        (
            "get orders where user = , id = 5",
            "The value of user is missing.",
        ),
        (
            "get orders where user == user1",
            "The value of user is missing.",
        ),
        (
            "get orders where user = user1 order_id = 17",
            "Write a comma before order_id.",
        ),
        (
            "get orders where user = 'user1' where = 17",
            "Write a comma before where.",
        ),
        ("get orders where user = Anna B", &spaces("B")),
        ("get orders where user = 'a'b", &spaces("b")),
        ("get orders where a = [1]b", &spaces("b")),
        ("get orders where user = 'Anna", "The second ' is missing."),
        (
            "get orders where user = \"Anna'",
            "The second \" is missing.",
        ),
        ("get orders where a = 1, a = 2", "a is there twice."),
        ("get orders where a = 1, 'a' = 2", "a is there twice."),
        ("get orders where a = {b}", json),
        ("get orders where a = [1, 2", json),
        ("get orders where a = [draft]", json),
        (
            "get photos where a = 1 to",
            "The path of a file is missing.",
        ),
        ("get photos where a = 1 to b c", &spaces("c")),
        ("get photos where a = 1 to b c = 5", "I did not expect c."),
        ("insert photos a = 1 from b from c", &spaces("from")),
        (
            "update orders where a = 1 set b = 2 set c = 3",
            &spaces("set"),
        ),
        (
            "update orders set b = 2 where a = 1 set c = 3",
            &spaces("set"),
        ),
        ("update orders b = 2", "Write where before b."),
        ("drop orders for ever", "I did not expect for."),
        ("create orders", "Say which field is the ID: with id = ..."),
        (
            "create orders with partition key = user",
            "Say which field is the ID: with id = ...",
        ),
        ("create orders id = name", "Write with before id."),
        ("create orders for ever", "I did not expect ever."),
        ("create orders with", "id = is missing."),
        (
            "create orders with key = name",
            "After with come partition key = and id =, not key.",
        ),
        (
            "create orders with partition id = name",
            "After with come partition key = and id =, not id.",
        ),
        (
            "create orders with id name",
            "After id has to come = and a value.",
        ),
        ("create orders with id = a, id = b", "id is there twice."),
        (
            "create orders with partition key = user id = name",
            "Write a comma before id.",
        ),
        ("create orders with id = name integer", &types("integer")),
        ("create orders with id = name number text", &types("text")),
        (
            "create photos for files with id = size",
            "No key of a file can have the name size, because every file has a size.",
        ),
    ] {
        assert_eq!(problem(line), expected, "{line}");
    }
    // Objects do not have a size of their own.
    read("create photos with id = size");
}

#[test]
fn the_hint_is_only_for_words_that_are_left_over() {
    let hint = |line| parse(line, " Hint.").unwrap_err().to_string();
    for line in [
        "get orders where user = user1 order_id = 17",
        "get orders where name = Anna B",
        "create orders with partition key = user id = name",
        "insert orders user = user1 price = 5",
    ] {
        assert_eq!(hint(line), format!("{} Hint.", problem(line)));
    }
    for line in ["gett orders", "get orders where user = 'a", "get"] {
        assert_eq!(hint(line), problem(line));
    }
}

#[test]
fn the_command_line_knows_where_a_sentence_begins() {
    for word in ["get", "GET", "get orders", " Show status", "quit;", "new"] {
        assert!(is_sentence(word), "{word}");
    }
    for word in [
        "", ";", "my-data", "gett", "get-it", "./get", "C:/get", "a get",
    ] {
        assert!(!is_sentence(word), "{word}");
    }
    for verb in VERBS.split(' ').filter(|verb| *verb != "new") {
        let result = parse(verb, "");
        let is_known = |problem: String| !problem.starts_with("I do not know");
        assert!(result.map_or_else(|problem| is_known(problem.to_string()), |_| true));
    }
}

#[test]
fn everything_in_the_help_is_a_sentence() {
    let (sentences, _) = HELP.split_once("\n\n").unwrap();
    let mut verbs: Vec<_> = VERBS.split(' ').filter(|verb| *verb != "new").collect();
    for line in sentences.lines() {
        // The explanation is far on the right.
        let example = line.split("   ").next().unwrap();
        let is_list = line.starts_with("begin") || line.starts_with("show");
        let examples = if is_list {
            example.split(", ").collect()
        } else {
            vec![example]
        };
        for example in examples {
            read(example);
            verbs.retain(|verb| !example.starts_with(verb));
        }
    }
    assert!(verbs.is_empty(), "{verbs:?} are missing");
    // It has to fit on a screen.
    assert!(HELP.lines().count() < 25 && HELP.lines().all(|line| line.len() < 100));
}

/// Always the same numbers, which look random.
struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from(self.0 >> 33).unwrap() % end
    }
}

#[test]
fn whatever_is_in_quotes_comes_back() {
    let mut random = Random(1);
    let parts = [
        "'", "\"", " ", ",", "=", ";", "\\", "{", "[", "a", "and", "é", "🎉", "\n", "\t", "\0",
    ];
    for _ in 0..20_000 {
        let [name, one, two] = [(); 3].map(|()| -> String {
            let count = random.below(8);
            (0..count)
                .map(|_| parts[random.below(parts.len())])
                .collect()
        });
        for quote in ["'", "\""] {
            let write =
                |text: &str| format!("{quote}{}{quote}", text.replace(quote, &quote.repeat(2)));
            let given = keys(&format!(
                "{}={},last={}",
                write(&name),
                write(&one),
                write(&two)
            ));
            let expected = [(&*name, quoted(&one)), ("last", quoted(&two))];
            assert_eq!(given, fields(expected));
        }
    }
}

#[test]
fn quotes_do_not_reserve_the_rest_of_the_line() {
    let field = |i| format!("'the name of {i}' = \"the \"\"value\"\" of {i}, it's \"\"long\"\"\"");
    let line = (0..1_000).map(field).collect::<Vec<_>>().join(", ");
    let fields = keys(&line);
    assert_eq!(fields.len(), 1_000);
    let value = quoted("the \"value\" of 999, it's \"long\"");
    assert_eq!(fields[999], ("the name of 999".to_owned(), value));
    let reserved = |(name, value): &(String, Given)| name.capacity() + value.text.capacity();
    let reserved: usize = fields.iter().map(reserved).sum();
    // A text with quotes in it grows, so it can have some space left.
    let most = 2 * line.len();
    assert!(reserved < most, "{reserved} bytes for {}", line.len());
}

#[test]
fn nothing_makes_it_panic() {
    let mut random = Random(2);
    let words = [
        "get",
        "insert",
        "update",
        "create",
        "orders",
        "where",
        "set",
        "from",
        "to",
        "with",
        "partition",
        "key",
        "id",
        "for",
        "files",
        "and",
        "number",
        "=",
        "=",
        "=",
        ",",
        ",",
        ";",
        "'",
        "\"",
        "[",
        "]",
        "{",
        "}",
        "\\",
        "a",
        "17",
        "é",
        "🎉",
        "[1, 2]",
        "'a b'",
    ];
    for _ in 0..50_000 {
        let mut line = String::new();
        for _ in 0..random.below(16) {
            line += words[random.below(words.len())];
            line += ["", " ", " "][random.below(3)];
        }
        let _ = parse(&line, "");
        let bytes: Vec<_> = line
            .bytes()
            .map(|byte| byte ^ (1 << random.below(16)) as u8)
            .collect();
        let _ = parse(&String::from_utf8_lossy(&bytes), "");
        let bytes: Vec<_> = (0..random.below(12))
            .map(|_| random.below(256) as u8)
            .collect();
        let _ = parse(
            &format!("get x where a = {}", String::from_utf8_lossy(&bytes)),
            "",
        );
    }
    // Neither does an endless depth.
    assert!(problem(&format!("get x where a = {}", "[".repeat(100_000))).contains("JSON"));
}
