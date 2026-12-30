//! Does what sentences say.

use std::fmt::Display;
use std::io::{BufRead, Write};
use std::mem;

use rmpv::Value;
use staticdb_store::{Changes, Check, Collection, Database, Error, Fill, Holds, KeyField, KeyType};
use tokio::fs::{self, File};
use tokio::io::{self, BufReader, ErrorKind};

use crate::Result;
use crate::place::Place;
use crate::sentence::{Fields, Sentence, is_space, parse};
use crate::table::{Table, fields};
use crate::values::{
    Row, cell, escape, from_part, json, read_object, replace, to_part, write_object,
};

#[cfg(test)]
mod tests;

pub const HELP: &str = r#"create orders with partition key = user, id = order_id number     makes a collection
create photos for files with partition key = user, id = name      makes one for files
insert orders user = user1, order_id = 17, price = 50              adds an object
get orders where user = user1, order_id = 17                       shows one object
get orders where user = user1                                      shows all of user1
get orders                                                         shows everything
update orders where user = user1, order_id = 17 set price = 60     changes fields
delete orders where user = user1, order_id = 17                    deletes an object or a file
insert photos user = user1, name = beach.jpg from C:/beach.jpg     copies a file in
get photos where user = user1, name = beach.jpg to C:/copy.jpg     copies it out
begin, commit, rollback                                            many changes, all or nothing
drop orders forever                                                deletes a collection
compact                                                            frees old space right away
show collections, show status, help, quit

Text with spaces, commas or = needs quotes: name = "Anna B"
What is in quotes is always text: zip = "01234"

On the command line of the computer, a whole sentence is in double quotes:
staticdb my-data new                                               makes a database
staticdb my-data                                                   asks for sentences
staticdb my-data "get users where name = 'Anna B'"                 does what it says
staticdb my-data --json "get orders"                               shows each object as JSON
For several SSDs, always name a folder on each, or a config file: staticdb shop.toml new"#;

/// How many rows a table has.
const PAGE: u64 = 100;

pub struct Shell<'a> {
    pub database: &'a Database,
    /// What is before each `>`.
    pub name: &'a str,
    pub is_json: bool,
    /// Whether a person writes the sentences.
    pub is_typed: bool,
    pub input: &'a mut dyn BufRead,
    pub output: &'a mut dyn Write,
    /// The changes since `begin`, and the partition key that all of them have.
    pub waiting: Option<(Changes, Option<Value>)>,
}

/// How many letters have to be changed, added or taken away to get from one to the other.
fn letters_apart(one: &str, other: &str) -> usize {
    let other: Vec<_> = other.chars().collect();
    let mut row: Vec<_> = (0..=other.len()).collect();
    for (at, letter) in one.chars().enumerate() {
        let mut before = mem::replace(&mut row[0], at + 1);
        for (column, wanted) in other.iter().enumerate() {
            let changed = before + usize::from(letter != *wanted);
            before = row[column + 1];
            row[column + 1] = changed.min(before + 1).min(row[column] + 1);
        }
    }
    row[other.len()]
}

/// Why a file of this computer cannot be read or made.
fn about_file(path: &str, is_new: bool, error: &io::Error) -> String {
    match error.kind() {
        ErrorKind::NotFound if is_new => format!("The folder of {path} does not exist."),
        ErrorKind::NotFound => format!("There is no file {path}."),
        ErrorKind::AlreadyExists => format!("There is a file {path} already."),
        _ => format!("{path}: {error}"),
    }
}

/// Why something cannot be changed together with what waits for `commit`.
fn about_waiting(one: &Place, error: &Error) -> String {
    match error {
        // Everything else that can be wrong with a key was looked at before.
        Error::Invalid(_) => format!(
            "The one with {} was changed since begin already. Write commit first.",
            one.describe()
        ),
        error => error.to_string(),
    }
}

impl Shell<'_> {
    /// Unlike `println!`, this does not panic if nobody listens any more.
    pub fn say(&mut self, answer: impl Display) -> Result<()> {
        Ok(self.output.write_all(format!("{answer}\n").as_bytes())?)
    }

    /// For what is not an object. Programs only want those.
    fn say_to_people(&mut self, answer: &str) -> Result<()> {
        match self.is_json {
            true => Ok(()),
            false => self.say(answer),
        }
    }

    /// Reads a sentence and does it. See [`parse`] for the hint.
    pub async fn once(&mut self, line: &str, hint: &str) -> Result<()> {
        self.run(parse(line, hint)?).await?;
        self.end()
    }

    /// Asks for sentences until there are no more. If nobody types them, it ends at the first problem.
    pub async fn ask(&mut self) -> Result<()> {
        if self.is_typed {
            self.say("help shows what you can write, and quit ends.")?;
        }
        let mut line = String::with_capacity(256);
        for number in 1.. {
            if self.is_typed {
                write!(self.output, "{}> ", self.name)?;
                self.output.flush()?;
            }
            line.clear();
            if self.input.read_line(&mut line)? == 0 {
                break;
            }
            // PowerShell can write this mark at the beginning.
            let line = line.trim_start_matches('\u{feff}');
            if line.chars().all(is_space) {
                continue;
            }
            let result = match parse(line, "") {
                Ok(Sentence::Quit) => break,
                Ok(sentence) => self.run(sentence).await,
                Err(problem) => Err(problem),
            };
            match result {
                Ok(()) => {}
                Err(problem) if self.is_typed => self.say(escape(&problem.to_string()))?,
                Err(problem) => match self.end() {
                    Ok(()) => fail!("line {number}: {problem}"),
                    Err(lost) => fail!("line {number}: {problem} {lost}"),
                },
            }
        }
        match self.end() {
            Err(problem) if self.is_typed => self.say(problem),
            result => result,
        }
    }

    /// Nobody can `commit` any more.
    fn end(&mut self) -> Result<()> {
        match self.waiting.take() {
            Some(_) => fail!("Nothing since begin was saved, because commit is missing."),
            None => Ok(()),
        }
    }

    async fn run(&mut self, sentence: Sentence) -> Result<()> {
        use Sentence::{Begin, Compact, Create, Drop};
        if self.waiting.is_some() && matches!(sentence, Create(..) | Drop(..) | Begin | Compact) {
            fail!("This has to wait until commit or rollback.");
        }
        match sentence {
            Sentence::Create(name, kind) => {
                if self.database.collection(&name).is_some() {
                    fail!("There is a collection {name} already.");
                }
                self.database.create_collection(&name, &kind).await?;
                self.say(format!("created {name}"))
            }
            Sentence::Insert(name, fields, from) => self.insert(&name, &fields, from).await,
            Sentence::Get(name, keys, to) => self.get(&name, &keys, to).await,
            Sentence::Update(name, keys, set) => self.update(&name, &keys, &set).await,
            Sentence::Delete(name, keys) => {
                let one = &self.find(&name, &keys, true)?;
                self.check_partition_key(one)?;
                if !one.collection.exists(one.address()).await? {
                    fail!("{}", one.none());
                }
                let delete = |all: &mut Changes| all.delete(&one.collection, one.address());
                self.save(one, "deleted", delete).await
            }
            Sentence::Drop(name, is_sure) => {
                self.collection(&name)?;
                if !is_sure {
                    fail!(
                        "This deletes {name} and everything in it. To do that, write: drop {name} forever"
                    );
                }
                self.database.delete_collection(&name).await?;
                self.say(format!("deleted {name}"))
            }
            Sentence::Begin => {
                self.waiting = Some((Changes::new(), None));
                self.say("Changes are saved with commit, or dropped with rollback.")
            }
            Sentence::Commit => {
                let waiting = self.waiting.take();
                let (changes, _) = waiting.ok_or("commit needs a begin before it.")?;
                self.database.commit(changes).await?;
                self.say("saved")
            }
            Sentence::Rollback => {
                let waiting = self.waiting.take();
                waiting.ok_or("rollback needs a begin before it.")?;
                self.say("nothing was changed")
            }
            Sentence::ShowCollections => self.show_collections(),
            Sentence::ShowStatus => self.show_status(),
            Sentence::Compact => {
                self.database.compact().await?;
                self.say("done")
            }
            Sentence::Help => self.say(HELP),
            Sentence::Quit => Ok(()),
        }
    }

    fn collection(&self, name: &str) -> Result<Collection> {
        if let Some(collection) = self.database.collection(name) {
            return Ok(collection);
        }
        let wanted = name.to_lowercase();
        let apart = |other: &Collection| letters_apart(&wanted, &other.name().to_lowercase());
        let nearest = self.database.collections().into_iter().min_by_key(apart);
        match nearest.filter(|nearest| apart(nearest) <= 2) {
            Some(nearest) => fail!(
                "There is no collection {name}. Did you mean {}?",
                nearest.name()
            ),
            None => fail!("There is no collection {name}."),
        }
    }

    /// Finds out what is meant with a `where`.
    fn find(&self, name: &str, fields: &Fields, is_one: bool) -> Result<Place> {
        let place = Place::new(self.collection(name)?, fields)?;
        let names = &place.names;
        let example = format!("where {} = ...", names.join(" = ..., "));
        if let Some((other, _)) = fields.iter().find(|(field, _)| !names.contains(field)) {
            let names = names.join(" and ");
            fail!("{name} can only be searched by {names}, not by {other}.");
        }
        let has_id = fields.iter().any(|(field, _)| Some(field) == names.last());
        if has_id && !place.is_one() {
            fail!("Say which {} too: {example}", names[0]);
        }
        if is_one && !has_id {
            fail!("Say which one: {example}");
        }
        Ok(place)
    }

    fn check_partition_key(&self, one: &Place) -> Result<()> {
        let now = &one.keys[0].1;
        match &self.waiting {
            Some((_, Some(before))) if before != now => {
                // The number 5 is not the text 5, but looks like it.
                let show = if cell(before) == cell(now) {
                    json
                } else {
                    cell
                };
                fail!(
                    "Between begin and commit, everything needs the same partition key. It was {}, not {}.",
                    show(before),
                    show(now)
                )
            }
            _ => Ok(()),
        }
    }

    /// Saves a change, or lets it wait for `commit`.
    async fn save(
        &mut self,
        one: &Place,
        done: &str,
        change: impl FnOnce(&mut Changes) -> std::result::Result<(), Error>,
    ) -> Result<()> {
        let Some((changes, partition_key)) = &mut self.waiting else {
            let mut changes = Changes::new();
            change(&mut changes)?;
            self.database.commit(changes).await?;
            return self.say(done);
        };
        change(changes).map_err(|error| about_waiting(one, &error))?;
        *partition_key = Some(one.keys[0].1.clone());
        self.say("noted, not saved yet")
    }

    async fn insert(&mut self, name: &str, fields: &Fields, from: Option<String>) -> Result<()> {
        let one = Place::new(self.collection(name)?, fields)?;
        let names = one.names.join(" and ");
        match (&from, one.is_file()) {
            _ if !one.is_one() => fail!("{name} needs {names}."),
            (None, true) => fail!("Say which file: from ..."),
            (Some(_), false) => fail!("from is only for files, and {name} has objects."),
            (_, true) if fields.len() > one.names.len() => fail!("Files only have {names}."),
            _ => {}
        }
        self.check_partition_key(&one)?;
        let mut object = Row::with_capacity(fields.len());
        for (name, given) in fields {
            let key = one.keys.iter().find(|(key, _)| key.as_str() == Some(name));
            let value = key.map_or_else(|| given.value(), |(_, key)| Ok(key.clone()))?;
            object.push((name.as_str().into(), value));
        }
        let object = write_object(object)?;
        let (collection, address) = (&one.collection, one.address());
        if collection.exists(address).await? {
            let instead = match one.is_file() {
                true => "To replace it, delete it first.",
                false => "To change it, use update.",
            };
            fail!("There is one already with {}. {instead}", one.describe());
        }
        let mut upload = None;
        if let Some(path) = from {
            // Otherwise, the file would be copied for nothing.
            if let Some((changes, _)) = &self.waiting {
                let result = changes.can_change(collection, address);
                result.map_err(|error| about_waiting(&one, &error))?;
            }
            let file = File::open(&path).await;
            let file = file.map_err(|error| about_file(&path, false, &error))?;
            let size = file.metadata().await?.len();
            upload = Some(collection.upload(address, file, Some(size)).await?);
        }
        let insert = |all: &mut Changes| match upload {
            Some(upload) => all.set_uploaded_if(collection, address, upload, Check::IsNew),
            None => all.set_if(collection, address, object, Check::IsNew),
        };
        self.save(&one, "saved", insert).await
    }

    async fn update(&mut self, name: &str, keys: &Fields, set: &Fields) -> Result<()> {
        let one = &self.find(name, keys, true)?;
        let (collection, address) = (&one.collection, one.address());
        if one.is_file() {
            fail!("A file cannot be changed. Delete it and insert the new one.");
        }
        if set.is_empty() {
            fail!("Say what changes: set ... = ...");
        }
        if let Some((name, _)) = set.iter().find(|(name, _)| one.names.contains(name)) {
            fail!("{name} cannot change, because it says which one it is.");
        }
        self.check_partition_key(one)?;
        let found = collection.get_with_version(address).await?;
        let (object, version) = found.ok_or_else(|| one.none())?;
        let mut object = read_object(&object)?;
        let mut changed = Vec::with_capacity(set.len());
        for (name, given) in set {
            let mut fields = object.iter_mut();
            let mut value = given.value()?;
            if let Some((_, now)) = fields.find(|(field, _)| field.as_str() == Some(name)) {
                replace(name, now, value)?;
                value = now.clone();
            } else {
                object.push((name.as_str().into(), value.clone()));
            }
            changed.push(format!("{} = {}", escape(name), cell(&value)));
        }
        let object = write_object(object)?;
        let check = Check::Is(version);
        let update = |all: &mut Changes| all.set_if(collection, address, object, check);
        let done = format!("changed: {}", changed.join(", "));
        self.save(one, &done, update).await
    }

    async fn get(&mut self, name: &str, keys: &Fields, to: Option<String>) -> Result<()> {
        let place = self.find(name, keys, to.is_some())?;
        if let Some(path) = to {
            if !place.is_file() {
                fail!("to is only for files, and {name} has objects.");
            }
            return self.copy(&place, &path).await;
        }
        if !place.is_one() {
            return self.list(&place).await;
        }
        let (collection, address) = (&place.collection, place.address());
        let found = if place.is_file() {
            let file = collection.get_stream(address).await?;
            file.map(|file| (None, file.size()))
        } else {
            let object = collection.get(address).await?;
            object.map(|object| (Some(object), 0))
        };
        let Some((object, size)) = found else {
            return self.say_to_people("Nothing found.");
        };
        let row = place.row(place.keys.clone(), object.as_deref(), size)?;
        match self.is_json {
            true => self.say(json(&row.into())),
            false => self.say(fields(&row)),
        }
    }

    /// Copies a file out. It never replaces one, and leaves none behind if it fails.
    async fn copy(&mut self, one: &Place, path: &str) -> Result<()> {
        let stream = one.collection.get_stream(one.address()).await?;
        let stream = stream.ok_or_else(|| one.none())?;
        let mut stream = BufReader::with_capacity(256 << 10, stream);
        let file = File::create_new(path).await;
        let mut file = file.map_err(|error| about_file(path, true, &error))?;
        let copied = io::copy_buf(&mut stream, &mut file).await;
        drop(file);
        if copied.is_err() {
            let _ = fs::remove_file(path).await;
        }
        copied?;
        self.say(format!("copied to {}", escape(path)))
    }

    /// Shows all with this partition key, or everything. Only one page of it is in memory.
    async fn list(&mut self, place: &Place) -> Result<()> {
        let partition_key = place.keys.first().map(|(_, key)| to_part(key));
        let mut list = place.collection.list(partition_key)?;
        let mut next = async || -> Result<Option<Row>> {
            let Some(found) = list.next().await? else {
                return Ok(None);
            };
            let keys = found.partition_key.into_iter().chain([found.id]);
            let names = place.names.iter().map(|name| name.as_str().into());
            let keys = names.zip(keys.map(from_part)).collect();
            place
                .row(keys, found.value.as_deref(), found.size)
                .map(Some)
        };
        let mut table = Table::default();
        for count in 0.. {
            let row = next().await;
            let is_full = count > 0 && count % PAGE == 0;
            // If there is a problem, everything before it is shown first.
            if is_full || !matches!(row, Ok(Some(_))) {
                self.say_table(&mut table)?;
            }
            match row? {
                None if count > 0 => break,
                None if place.keys.is_empty() => return self.say_to_people("Nothing in it yet."),
                None => return self.say_to_people("Nothing found."),
                Some(_) if is_full && !self.goes_on()? => break,
                Some(row) => self.add(&mut table, row)?,
            }
        }
        Ok(())
    }

    /// Between two pages, a person can stop.
    fn goes_on(&mut self) -> Result<bool> {
        if !self.is_typed {
            self.say_to_people("")?;
            return Ok(true);
        }
        self.say("Enter shows more, any other word stops.")?;
        let mut answer = String::new();
        Ok(self.input.read_line(&mut answer)? > 0 && answer.trim().is_empty())
    }

    /// Adds a row to a table. As JSON, it is shown right away, and the table stays empty.
    fn add(&mut self, table: &mut Table, row: Row) -> Result<()> {
        if self.is_json {
            return self.say(json(&row.into()));
        }
        table.add(row);
        Ok(())
    }

    fn say_table(&mut self, table: &mut Table) -> Result<()> {
        if !table.is_empty() {
            self.say(mem::take(table))?;
        }
        Ok(())
    }

    fn show_collections(&mut self) -> Result<()> {
        let all = self.database.collections();
        if all.is_empty() {
            return self.say_to_people("There are no collections yet.");
        }
        let key = |KeyField { name, ty }: &KeyField| match ty {
            KeyType::Text => name.to_string(),
            KeyType::Number => format!("{name} number"),
            KeyType::Bytes => format!("{name} bytes"),
        };
        let mut table = Table::default();
        for collection in all {
            let kind = collection.kind();
            let partition_key = kind.partition_key.as_ref().map(|field| key(field).into());
            let none = if self.is_json { Value::Nil } else { "-".into() };
            let holds = match kind.holds {
                Holds::Objects => "objects",
                Holds::Files => "files",
            };
            let row = vec![
                ("collection".into(), collection.name().into()),
                ("partition key".into(), partition_key.unwrap_or(none)),
                ("id".into(), key(&kind.id).into()),
                ("holds".into(), holds.into()),
            ];
            self.add(&mut table, row)?;
        }
        self.say_table(&mut table)
    }

    #[expect(clippy::cast_precision_loss, reason = "it is rounded anyway")]
    fn show_status(&mut self) -> Result<()> {
        let mut table = Table::default();
        for status in self.database.stores() {
            let state = match status.fill {
                _ if status.is_stopped => "stopped, so open it again",
                Fill::Normal => "fine",
                Fill::Warning => "nearly full",
                Fill::Full => "full",
            };
            let size = |bytes: u64| -> Value {
                match self.is_json {
                    true => bytes.into(),
                    false => format!("{:.1} GB", bytes as f64 / f64::from(1 << 30)).into(),
                }
            };
            let row = vec![
                ("store".into(), status.store.into()),
                ("used".into(), size(status.used)),
                ("limit".into(), size(status.limit)),
                ("free".into(), size(status.free)),
                ("state".into(), state.into()),
            ];
            self.add(&mut table, row)?;
        }
        self.say_table(&mut table)
    }
}
