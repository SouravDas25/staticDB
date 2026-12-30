//! Sentences like `get orders where user = user1`. Nothing here knows a database.

use serde_json::Deserializer;
use staticdb_store::{Holds, KeyField, KeyType, Kind};

use crate::Result;

#[cfg(test)]
mod tests;

/// What can come after the folders on the command line. All but `new` begin a sentence.
const VERBS: &str =
    "new create insert get update delete drop begin commit rollback show compact help quit";

/// What somebody wants. The text is the name of the collection.
#[derive(Debug, PartialEq)]
pub enum Sentence {
    Create(String, Kind),
    /// The fields, and where a file comes from.
    Insert(String, Fields, Option<String>),
    /// What is after `where`, which can be nothing, and where a file goes.
    Get(String, Fields, Option<String>),
    /// What is after `where` and after `set`.
    Update(String, Fields, Fields),
    Delete(String, Fields),
    /// Whether it says `forever`.
    Drop(String, bool),
    Begin,
    Commit,
    Rollback,
    ShowCollections,
    ShowStatus,
    Compact,
    Help,
    Quit,
}

/// Names and values. No name is there twice.
pub type Fields = Vec<(String, Given)>;

/// A value as it was written. What it means can depend on the collection.
#[derive(Debug, PartialEq)]
pub struct Given {
    pub text: String,
    pub is_quoted: bool,
}

/// Whether this word of the command line begins a sentence. Otherwise, it is a folder.
pub fn is_sentence(word: &str) -> bool {
    let verb = word.split(is_space).find(|word| !word.is_empty());
    verb.is_some_and(|verb| {
        VERBS
            .split(' ')
            .any(|known| known.eq_ignore_ascii_case(verb))
    })
}

/// At the end of a sentence, a `;` is like a space.
pub fn is_space(c: char) -> bool {
    c == ';' || c.is_whitespace()
}

/// Reads a sentence. If there is a word too much, the problem ends with this hint.
pub fn parse(line: &str, hint: &str) -> Result<Sentence> {
    let mut words = Words {
        rest: line.trim_end_matches(is_space).trim_start(),
        before_field: "Write where before",
        otherwise: "",
        hint,
    };
    let verb = words.next("A command")?;
    let sentence = match verb.to_lowercase().as_str() {
        "create" => words.create()?,
        "insert" => Sentence::Insert(words.collection()?, words.fields()?, words.path("from")?),
        "get" => Sentence::Get(
            words.collection()?,
            words.after("where")?,
            words.path("to")?,
        ),
        "update" => {
            let (name, mut set) = (words.collection()?, words.after("set")?);
            let keys = words.after("where")?;
            if set.is_empty() {
                set = words.after("set")?;
            }
            Sentence::Update(name, keys, set)
        }
        "delete" => Sentence::Delete(words.collection()?, words.after("where")?),
        "drop" => Sentence::Drop(words.collection()?, words.takes("forever")),
        "show" if words.takes("collections") => Sentence::ShowCollections,
        "show" if words.takes("status") => Sentence::ShowStatus,
        "show" => fail!("There are show collections and show status."),
        "begin" => Sentence::Begin,
        "commit" => Sentence::Commit,
        "rollback" => Sentence::Rollback,
        "compact" => Sentence::Compact,
        "help" => Sentence::Help,
        "quit" => Sentence::Quit,
        _ => fail!("I do not know {verb}. Try help."),
    };
    words.end()?;
    Ok(sentence)
}

/// What is left of a sentence.
struct Words<'a> {
    /// Never begins with a space.
    rest: &'a str,
    /// What to say if a field is too much.
    before_field: &'static str,
    /// What to add if something else is.
    otherwise: &'static str,
    hint: &'a str,
}

/// The first word, which is empty before a comma or `=`, and what comes after it.
fn split(text: &str) -> (&str, &str) {
    let is_end = |c: char| c.is_whitespace() || c == ',' || c == '=';
    let (word, rest) = text.split_at(text.find(is_end).unwrap_or(text.len()));
    (word, rest.trim_start())
}

impl Words<'_> {
    /// Takes a word, or text in quotes.
    fn next(&mut self, what: &str) -> Result<String> {
        let Some(quote) = self.rest.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            let (word, rest) = split(self.rest);
            if word.is_empty() {
                fail!("{what} is missing.");
            }
            self.rest = rest;
            return Ok(word.to_owned());
        };
        // The first part reserves what it needs. The rest of the line can be much longer.
        let mut text = String::new();
        let mut rest = &self.rest[1..];
        loop {
            let Some((part, after)) = rest.split_once(quote) else {
                fail!("The second {quote} is missing.");
            };
            text += part;
            // Two of them stand for one that belongs to the text.
            let Some(after) = after.strip_prefix(quote) else {
                self.rest = after.trim_start();
                return Ok(text);
            };
            text.push(quote);
            rest = after;
        }
    }

    /// Takes this word if it is the next one. Before `=`, it would be the name of a field.
    fn takes(&mut self, wanted: &str) -> bool {
        let (word, rest) = split(self.rest);
        let is_next = word.eq_ignore_ascii_case(wanted) && !rest.starts_with('=');
        if is_next {
            self.rest = rest;
        }
        is_next
    }

    /// Whether another field comes after this one.
    fn takes_comma(&mut self) -> bool {
        let rest = self.rest.strip_prefix(',');
        self.rest = rest.map_or(self.rest, str::trim_start);
        self.takes("and") || rest.is_some()
    }

    fn collection(&mut self) -> Result<String> {
        self.next("The name of a collection")
    }

    /// Takes `=` and what comes after it.
    fn value(&mut self, name: &str) -> Result<Given> {
        let Some(rest) = self.rest.strip_prefix('=') else {
            fail!("After {name} has to come = and a value.");
        };
        self.rest = rest.trim_start();
        let is_quoted = self.rest.starts_with(['"', '\'']);
        if !self.rest.starts_with(['{', '[']) {
            let text = self.next(&format!("The value of {name}"))?;
            return Ok(Given { text, is_quoted });
        }
        let mut json = Deserializer::from_str(self.rest).into_iter::<serde_json::Value>();
        if !matches!(json.next(), Some(Ok(_))) {
            fail!(
                "What begins with [ or {{ has to be JSON, and this is not. In quotes, it is text."
            );
        }
        let (text, rest) = self.rest.split_at(json.byte_offset());
        self.rest = rest.trim_start();
        let text = text.to_owned();
        Ok(Given { text, is_quoted })
    }

    fn fields(&mut self) -> Result<Fields> {
        let mut fields = Fields::with_capacity(4);
        loop {
            let name = self.next("The name of a field")?;
            let value = self.value(&name)?;
            if fields.iter().any(|(other, _)| *other == name) {
                fail!("{name} is there twice.");
            }
            fields.push((name, value));
            if !self.takes_comma() {
                self.before_field = "Write a comma before";
                self.otherwise = " What has spaces needs quotes.";
                return Ok(fields);
            }
        }
    }

    /// The fields after this word, if it is there.
    fn after(&mut self, word: &str) -> Result<Fields> {
        match self.takes(word) {
            true => self.fields(),
            false => Ok(Fields::new()),
        }
    }

    /// The path after this word, if it is there.
    fn path(&mut self, word: &str) -> Result<Option<String>> {
        if !self.takes(word) {
            return Ok(None);
        }
        self.before_field = "I did not expect";
        self.next("The path of a file").map(Some)
    }

    fn create(&mut self) -> Result<Sentence> {
        self.before_field = "Write with before";
        let name = self.collection()?;
        let holds = match self.takes("for") && self.takes("files") {
            true => Holds::Files,
            false => Holds::Objects,
        };
        let mut keys = [None, None];
        let mut is_more = self.takes("with");
        while is_more {
            let at = usize::from(!self.takes("partition"));
            let wanted = ["key", "id"][at];
            let word = self.next("id =")?;
            if !word.eq_ignore_ascii_case(wanted) {
                fail!("After with come partition key = and id =, not {word}.");
            }
            let name = self.value(wanted)?.text.into();
            let ty = if self.takes("number") {
                KeyType::Number
            } else if self.takes("bytes") {
                KeyType::Bytes
            } else {
                self.takes("text");
                KeyType::Text
            };
            if keys[at].replace(KeyField { name, ty }).is_some() {
                fail!("{wanted} is there twice.");
            }
            is_more = self.takes_comma();
            self.before_field = "Write a comma before";
            self.otherwise = " There are text, number and bytes.";
        }
        let is_size = |key: &KeyField| *key.name == *"size";
        if holds == Holds::Files && keys.iter().flatten().any(is_size) {
            fail!("No key of a file can have the name size, because every file has a size.");
        }
        let [partition_key, Some(id)] = keys else {
            self.end()?;
            fail!("Say which field is the ID: with id = ...");
        };
        let kind = Kind {
            holds,
            partition_key,
            id,
        };
        Ok(Sentence::Create(name, kind))
    }

    /// Fails if there is still something.
    fn end(&self) -> Result<()> {
        let (word, rest) = split(self.rest);
        let word = match word {
            "" if rest.is_empty() => return Ok(()),
            "" if rest.starts_with(',') => "a comma",
            "" => "=",
            _ if rest.starts_with('=') => fail!("{} {word}.{}", self.before_field, self.hint),
            word => word,
        };
        fail!("I did not expect {word}.{}{}", self.otherwise, self.hint);
    }
}
