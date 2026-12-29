//! The config file: the folders of a database and its settings, for all programs that open it.

#[cfg(test)]
mod tests;

use std::fmt;
use std::fs;
use std::path::Path;

use serde::Deserialize;
use serde::de::{self, Deserializer, Unexpected, Visitor};
use toml::Spanned;

use crate::options::{Folder, Options};
use staticdb_types::Error;

/// Everything that is needed to open a database.
#[derive(Debug)]
pub struct Config {
    /// Where it is.
    pub folders: Vec<Folder>,
    /// How it is opened.
    pub options: Options,
}

/// What is in the file. The names are those of [`Folder`] and [`Options`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    folders: Vec<Entry>,
    largest_value: Option<Size>,
    stream_memory: Option<Size>,
    stream_buffer: Option<Size>,
    cache_memory: Option<Size>,
    #[serde(default)]
    without_missing: bool,
}

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    expecting = "a folder like { path = \"D:/data\" }"
)]
struct Entry {
    path: Spanned<String>,
    limit: Option<Size>,
}

/// A number of bytes, written like `"500 GB"`. Without a unit, nobody could tell what a number means.
#[derive(Clone, Copy)]
struct Size(u64);

impl<'de> Deserialize<'de> for Size {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        from.deserialize_str(SizeVisitor)
    }
}

struct SizeVisitor;

impl Visitor<'_> for SizeVisitor {
    type Value = Size;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a whole number of KB, MB, GB or TB in quotes, like \"500 GB\"")
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<Size, E> {
        size(text).ok_or_else(|| E::invalid_value(Unexpected::Str(text), &self))
    }
}

fn size(text: &str) -> Option<Size> {
    let end = text.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = text.split_at(end);
    // As in Windows, 1 GB is 1,024 MB.
    let unit = match unit.trim_start().to_ascii_uppercase().as_str() {
        "KB" => 1 << 10,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        "TB" => 1 << 40,
        _ => return None,
    };
    number.parse::<u64>().ok()?.checked_mul(unit).map(Size)
}

/// Whether this is a config file and not a folder. Only the name decides, so a file that is not there
/// never becomes a new folder.
pub(crate) fn is_config(path: &Path) -> bool {
    let extension = path.extension();
    extension.is_some_and(|extension| extension.eq_ignore_ascii_case("toml"))
}

impl Config {
    /// What the config file at this path says, if it ends with `.toml`. Every other path is a folder,
    /// which is opened with the normal settings.
    pub fn at(path: &Path) -> Result<Self, Error> {
        if !is_config(path) {
            return Ok(Self {
                folders: vec![Folder::new(path)],
                options: Options::default(),
            });
        }
        let name = path.display();
        let failed = |problem: String| Error::Config(problem.into());
        let text = fs::read_to_string(path);
        let text = text.map_err(|error| failed(format!("{name} could not be read: {error}")))?;
        let folder = path.parent().unwrap_or(Path::new(""));
        Self::read(&text, folder).map_err(|problem| failed(format!("{name}{problem}")))
    }

    /// Reads the text of a file in this folder. A problem begins with where it is.
    fn read(text: &str, folder: &Path) -> Result<Self, String> {
        let problem = |start: usize, problem: &str| {
            let before = text.bytes().take(start);
            let line = before.filter(|byte| *byte == b'\n').count();
            let has_backslash = text
                .lines()
                .nth(line)
                .is_some_and(|line| line.contains('\\'));
            let hint = match has_backslash {
                true => ". In a path, write / instead of \\.",
                false => "",
            };
            format!(", line {}: {problem}{hint}", line + 1)
        };
        let file: File = toml::from_str(text).map_err(|error| {
            let start = error.span().map_or(0, |span| span.start);
            problem(start, error.message())
        })?;
        let mut folders = Vec::with_capacity(file.folders.len());
        for Entry { path, limit } in file.folders {
            // "D:\new" has a line break in it.
            if path.get_ref().contains(char::is_control) {
                return Err(problem(path.span().start, "this is not a path"));
            }
            folders.push(Folder {
                // It means the same folder wherever a program is started.
                path: folder.join(path.into_inner()),
                limit: limit.map(|Size(bytes)| bytes),
            });
        }
        let normal = Options::default();
        let memory = |size: Option<Size>, normal| {
            size.map_or(normal, |Size(bytes)| {
                usize::try_from(bytes).unwrap_or(usize::MAX)
            })
        };
        let options = Options {
            largest_value: file
                .largest_value
                .map_or(normal.largest_value, |Size(bytes)| bytes),
            stream_memory: memory(file.stream_memory, normal.stream_memory),
            stream_buffer: memory(file.stream_buffer, normal.stream_buffer),
            cache_memory: memory(file.cache_memory, normal.cache_memory),
            without_missing: file.without_missing,
        };
        Ok(Self { folders, options })
    }
}
