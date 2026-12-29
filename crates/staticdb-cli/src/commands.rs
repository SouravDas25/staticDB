//! What the shell can do.

use staticdb::{Address, Changes, Database, Files, Fill, Keys, Status};
use tokio::fs::{self, File};
use tokio::io::{self, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::Result;
use crate::objects::{to_bytes, to_json};

/// What is after the name of each command, and what it does.
const COMMANDS: [(&str, &str, &str); 11] = [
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
        "limit",
        "<store> <GiB>",
        "change how much a folder may take",
    ),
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
            database.create_files(name, Keys::Plain).await?;
            "created"
        }
        ["create", name, "partition-key"] => {
            database.create_files(name, Keys::WithPartition).await?;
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
            let files = find(database, name)?;
            let address = address(&files, keys)?;
            let mut changes = Changes::new();
            changes.set(&files, address, to_bytes(object, keys)?)?;
            database.commit(changes).await?;
            "saved"
        }
        ["delete", name, ref keys @ ..] => {
            let files = find(database, name)?;
            let mut changes = Changes::new();
            changes.delete(&files, address(&files, keys)?)?;
            database.commit(changes).await?;
            "deleted"
        }
        ["upload", name, ref keys @ .., path] => {
            upload(database, &find(database, name)?, keys, path).await?;
            "saved"
        }
        ["download", name, ref keys @ .., path] => {
            download(&find(database, name)?, keys, path).await?;
            "saved"
        }
        ["limit", store, limit] => {
            let limit: u64 = limit
                .parse()
                .map_err(|_| "the limit has to be a whole number")?;
            let store = store.parse().map_err(|_| "the store has to be a number")?;
            database.set_limit(store, limit.saturating_mul(GIB))?;
            "changed"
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

fn find(database: &Database, name: &str) -> Result<Files> {
    // Objects and files are the same kind of collection for the database.
    let files = database.files(name);
    files.ok_or_else(|| format!("there is no collection {name}").into())
}

fn address<'a>(files: &Files, keys: &[&'a str]) -> Result<Address<'a>> {
    match (files.keys(), keys) {
        (Keys::Plain, [key]) => Ok((*key).into()),
        (Keys::WithPartition, [partition_key, key]) => Ok((*partition_key, *key).into()),
        (keys, _) => Err(format!("an address in {} is {}", files.name(), parts(keys)).into()),
    }
}

const fn parts(keys: Keys) -> &'static str {
    match keys {
        Keys::Plain => "a key",
        Keys::WithPartition => "a partition key and a key",
    }
}

fn collections(database: &Database) -> String {
    let names = database.names();
    let all = names.iter().filter_map(|name| database.files(name));
    let all: Vec<_> = all
        .map(|files| format!("{}: {}", files.name(), parts(files.keys())))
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

async fn get(files: &Files, keys: &[&str]) -> Result<String> {
    let stream = files.get_stream(address(files, keys)?).await?;
    let mut stream = stream.ok_or(NOTHING)?;
    let size = stream.size();
    if size <= MOST_SHOWN {
        let mut bytes = Vec::with_capacity(usize::try_from(size)?);
        stream.read_to_end(&mut bytes).await?;
        if let Some(json) = to_json(&bytes) {
            return Ok(json);
        }
    }
    Ok(format!(
        "a file with {size} bytes, which `download` can save on this computer"
    ))
}

async fn upload(database: &Database, files: &Files, keys: &[&str], path: &str) -> Result<()> {
    let address = address(files, keys)?;
    let file = File::open(path)
        .await
        .map_err(|error| format!("{path}: {error}"))?;
    let size = file.metadata().await?.len();
    let upload = files.upload(address, file, Some(size)).await?;
    let mut changes = Changes::new();
    changes.set_uploaded(files, address, upload)?;
    Ok(database.commit(changes).await?)
}

/// Never replaces a file, and leaves none behind if it fails.
async fn download(files: &Files, keys: &[&str], path: &str) -> Result<()> {
    let stream = files.get_stream(address(files, keys)?).await?;
    let mut stream = BufReader::with_capacity(256 << 10, stream.ok_or(NOTHING)?);
    let file = File::create_new(path).await;
    let mut file = file.map_err(|error| format!("{path}: {error}"))?;
    let mut result = io::copy_buf(&mut stream, &mut file).await.map(drop);
    if result.is_ok() {
        result = file.flush().await;
    }
    drop(file);
    if result.is_err() {
        fs::remove_file(path).await?;
    }
    Ok(result?)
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
