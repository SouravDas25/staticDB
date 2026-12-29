//! What the shell can do.

use staticdb_store::{
    Address, Changes, Collection, Database, Fill, Holds, KeyField, KeyType, Kind, Part, Status,
};
use tokio::fs::{self, File};
use tokio::io::{self, AsyncReadExt, BufReader};

use crate::Result;
use crate::objects::{to_bytes, to_json};

/// What is after the name of each command, and what it does.
const COMMANDS: [(&str, &str, &str); 10] = [
    ("collections", "", "show all collections"),
    (
        "create",
        "<collection> [partition-key]",
        "create a collection",
    ),
    (
        "drop",
        "<collection> forever",
        "delete a collection and all that is in it",
    ),
    ("get", "<collection> <address>", "show an object"),
    ("put", "<collection> <address> <object>", "save an object"),
    (
        "delete",
        "<collection> <address>",
        "delete an object or a file",
    ),
    (
        "upload",
        "<collection> <address> <file>",
        "copy a file from this computer into the database",
    ),
    (
        "download",
        "<collection> <address> <file>",
        "copy a file from the database to this computer",
    ),
    ("stores", "", "show how full each folder is"),
    (
        "compact",
        "",
        "free what was replaced and deleted, which can take long",
    ),
];

/// Larger objects are not shown.
const MOST_SHOWN: u64 = 16 << 20;
const GIB: u64 = 1 << 30;

/// Whether this begins a command after the folders.
pub fn is_command(word: &str) -> bool {
    word == "help" || word == "new" || COMMANDS.iter().any(|(name, ..)| *name == word)
}

fn usage(name: &str, parts: &str) -> String {
    format!("{name} {parts}").trim_end().to_owned()
}

pub fn help() -> String {
    let mut help = r#"staticdb <folder>... new         makes a new database
staticdb <folder>... <command>   runs one command
staticdb <folder>...             asks for commands, until `quit`

A database can have several folders, one on each SSD. It needs all of them each time.

An address is a key, or a partition key and a key. Words with spaces need quotes:
    get orders "user 1" order-17
An object is written in JSON, and has its keys in it as well:
    put orders "user 1" order-17 {"user": "user 1", "id": "order-17", "price": 50}
With `-` instead of an object, `staticdb <folder> put ...` reads it from another program.
"#
    .to_owned();
    for (name, parts, what) in COMMANDS {
        help += &format!("\n{:<40} {what}", usage(name, parts));
    }
    help
}

/// Splits a line into words. An object begins with `{` and goes to the end of the line.
pub fn words(line: &str) -> Result<Vec<String>> {
    let mut words = Vec::with_capacity(8);
    let mut rest = line.trim();
    while !rest.is_empty() {
        let (word, after) = if rest.starts_with('{') {
            (rest, "")
        } else if let Some(quoted) = rest.strip_prefix('"') {
            quoted.split_once('"').ok_or("the second \" is missing")?
        } else {
            rest.split_once(char::is_whitespace).unwrap_or((rest, ""))
        };
        words.push(word.to_owned());
        rest = after.trim_start();
    }
    Ok(words)
}

/// Runs one command, and gives what to show.
pub async fn run(database: &Database, words: &[String]) -> Result<String> {
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let done = match words[..] {
        ["help"] => return Ok(help()),
        ["collections"] => return Ok(collections(database)),
        ["stores"] => {
            let stores: Vec<_> = database.stores().iter().map(show_store).collect();
            return Ok(stores.join("\n"));
        }
        ["create", name] => {
            database.create_collection(name, &kind(false)).await?;
            "created"
        }
        ["create", name, "partition-key"] => {
            database.create_collection(name, &kind(true)).await?;
            "created"
        }
        ["drop", name] => {
            find(database, name)?;
            let problem = format!(
                "this deletes {name} and all that is in it. To do that, write: drop {name} forever"
            );
            return Err(problem.into());
        }
        ["drop", name, "forever"] => match database.delete_collection(name).await? {
            true => "deleted",
            false => return Err(format!("there is no collection {name}").into()),
        },
        ["get", name, ref keys @ ..] => return get(&find(database, name)?, keys).await,
        ["put", name, ref keys @ .., object] => {
            let collection = find(database, name)?;
            let keys = parts(&collection, keys)?;
            let mut changes = Changes::new();
            changes.set(&collection, address(&keys), to_bytes(object, &keys)?)?;
            database.commit(changes).await?;
            "saved"
        }
        ["delete", name, ref keys @ ..] => {
            let collection = find(database, name)?;
            let keys = parts(&collection, keys)?;
            collection.delete(address(&keys)).await?;
            "deleted"
        }
        ["upload", name, ref keys @ .., path] => {
            upload(&find(database, name)?, keys, path).await?;
            "saved"
        }
        ["download", name, ref keys @ .., path] => {
            download(&find(database, name)?, keys, path).await?;
            "saved"
        }
        ["compact"] => {
            database.compact().await?;
            "done"
        }
        _ => {
            let known = COMMANDS
                .iter()
                .find(|(name, ..)| words.first() == Some(name));
            let problem = match known {
                Some((name, parts, _)) => format!("it has to be: {}", usage(name, parts)),
                None => "there is no such command. `help` shows all of them".to_owned(),
            };
            return Err(problem.into());
        }
    };
    Ok(done.to_owned())
}

/// What the shell creates. Files can be in it as well.
fn kind(has_partition_key: bool) -> Kind {
    let field = |name: &str| KeyField {
        name: name.into(),
        ty: KeyType::Text,
    };
    Kind {
        holds: Holds::Objects,
        partition_key: has_partition_key.then(|| field("partition_key")),
        id: field("key"),
    }
}

fn find(database: &Database, name: &str) -> Result<Collection> {
    let collection = database.collection(name);
    collection.ok_or_else(|| format!("there is no collection {name}").into())
}

/// What the words of an address are in this collection. Programs can have other keys than text.
fn parts<'a>(collection: &Collection, words: &[&'a str]) -> Result<Vec<Part<'a>>> {
    let kind = collection.kind();
    let types = kind.partition_key.iter().chain([&kind.id]);
    let types: Vec<_> = types.map(|field| field.ty).collect();
    if types.len() != words.len() {
        let (name, needed) = (collection.name(), needed(kind));
        return Err(format!("an address in {name} is {needed}").into());
    }
    let part = |(ty, word): (KeyType, &&'a str)| {
        Ok(match ty {
            KeyType::Text => Part::Text(word),
            KeyType::Bytes => Part::Bytes(word.as_bytes()),
            KeyType::Number => {
                let number = word.parse();
                Part::Number(number.map_err(|_| format!("{word} is not a whole number"))?)
            }
        })
    };
    types.into_iter().zip(words).map(part).collect()
}

fn address<'a>(parts: &[Part<'a>]) -> Address<'a> {
    match *parts {
        [partition_key, key] => (partition_key, key).into(),
        _ => parts[0].into(),
    }
}

const fn needed(kind: &Kind) -> &'static str {
    match kind.partition_key {
        None => "a key",
        Some(_) => "a partition key and a key",
    }
}

fn collections(database: &Database) -> String {
    let all = database.collections();
    let all: Vec<_> = all
        .iter()
        .map(|one| format!("{}: {}", one.name(), needed(one.kind())))
        .collect();
    match all.is_empty() {
        true => "there are no collections yet".to_owned(),
        false => all.join("\n"),
    }
}

#[expect(clippy::cast_precision_loss, reason = "it is rounded anyway")]
fn show_store(status: &Status) -> String {
    let [used, limit, free] =
        [status.used, status.limit, status.free].map(|bytes| bytes as f64 / GIB as f64);
    let state = match status.fill {
        _ if status.is_stopped => ", stopped after an error, so open the database again",
        Fill::Normal => "",
        Fill::Warning => ", nearly full",
        Fill::Full => ", full",
    };
    let store = status.store;
    format!("store {store}: {used:.1} of {limit:.1} GiB used, room for {free:.1} GiB{state}")
}

const NOTHING: &str = "there is nothing at this address";

async fn get(collection: &Collection, keys: &[&str]) -> Result<String> {
    let address = address(&parts(collection, keys)?);
    let stream = collection.get_stream(address).await?;
    let mut stream = stream.ok_or(NOTHING)?;
    let size = stream.size();
    if size > MOST_SHOWN {
        return Ok(format!(
            "{size} bytes are too much to show. `download` can save them on this computer"
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size)?);
    stream.read_to_end(&mut bytes).await?;
    let is_file = || format!("a file with {size} bytes. `download` can save it on this computer");
    Ok(to_json(&bytes).unwrap_or_else(is_file))
}

async fn upload(collection: &Collection, keys: &[&str], path: &str) -> Result<()> {
    let address = address(&parts(collection, keys)?);
    let file = File::open(path)
        .await
        .map_err(|error| format!("{path}: {error}"))?;
    let size = file.metadata().await?.len();
    let upload = collection.upload(address, file, Some(size)).await?;
    let mut changes = Changes::new();
    changes.set_uploaded(collection, address, upload)?;
    Ok(collection.commit(changes).await?)
}

/// Never replaces a file, and leaves none behind if it fails.
async fn download(collection: &Collection, keys: &[&str], path: &str) -> Result<()> {
    let address = address(&parts(collection, keys)?);
    let stream = collection.get_stream(address).await?;
    let mut stream = BufReader::with_capacity(256 << 10, stream.ok_or(NOTHING)?);
    let file = File::create_new(path).await;
    let mut file = file.map_err(|error| format!("{path}: {error}"))?;
    let copied = io::copy_buf(&mut stream, &mut file).await;
    drop(file);
    if copied.is_err() {
        let _ = fs::remove_file(path).await;
    }
    copied?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_split_into_words() {
        let split = |line| words(line).unwrap();
        assert!(split(" \r\n").is_empty());
        assert_eq!(
            split("get  orders\torder-17\r\n"),
            ["get", "orders", "order-17"]
        );
        assert_eq!(
            split(r#"get "user 1" "" a"b"#),
            ["get", "user 1", "", "a\"b"]
        );
        assert_eq!(
            split(r#"put a {"b": "c d"} "#),
            ["put", "a", r#"{"b": "c d"}"#]
        );
        assert_eq!(split(r#"get "{a" b"#), ["get", "{a", "b"]);
        assert!(words(r#"get "user 1"#).is_err());
    }
}
