//! Command-line program for StaticDB.
//!
//! `staticdb <folder>... "<sentence>"` does what the sentence says, and without one, it asks for them. Instead of
//! the folders, there can be a config file. How a sentence is read is in [`sentence`], and what it does in [`shell`].

/// Ends a function with a problem that is said in this way.
macro_rules! fail {
    ($($text:tt)*) => { return Err(format!($($text)*).into()) };
}

mod place;
mod sentence;
mod shell;
mod table;
mod values;

use std::env;
use std::error::Error;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use staticdb_store::{Config, Database, Folder, Options};

use shell::{HELP, Shell};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// For a sentence that came as several words and has something left over.
const NEEDS_QUOTES: &str = " On the command line of the computer, the whole sentence needs double quotes, \
                            because PowerShell takes the commas out.";

fn main() -> ExitCode {
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    let result = runtime.map_err(Into::into);
    match result.and_then(|runtime| runtime.block_on(start())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("{}", values::escape(&problem.to_string()));
            ExitCode::FAILURE
        }
    }
}

async fn start() -> Result<()> {
    let arguments = env::args_os().skip(1).map(|word| word.into_string());
    let mut names = arguments
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|word| format!("{} is not text.", word.display()))?;
    // The folders come first, and end where the sentence begins.
    let is_end = |word: &String| word == "--json" || sentence::is_sentence(word);
    let end = names.iter().position(is_end);
    let mut words = names.split_off(end.unwrap_or(names.len()));
    let is_json = words.first().is_some_and(|word| word == "--json");
    let words = words.split_off(usize::from(is_json));
    let line = words.join(" ");
    if names.is_empty() || names == ["--help"] || line == "help" {
        return Ok(writeln!(io::stdout(), "{HELP}")?);
    }

    let Config { folders, options } = match &names[..] {
        [name] => Config::at(name.as_ref())?,
        _ => Config {
            folders: names.iter().map(Folder::new).collect(),
            options: Options::default(),
        },
    };
    let is_new = line == "new";
    // Without this, a wrong word would make a new folder.
    let is_wrong = |folder: &&Folder| folder.path.join("STORE").exists() == is_new;
    if let Some(folder) = folders.iter().find(is_wrong) {
        let folder = folder.path.display().to_string();
        if is_new {
            fail!("There is a database in {folder} already.");
        }
        if !names.contains(&folder) {
            fail!(
                "There is no database in {folder}. To make it: staticdb {} new",
                names[0]
            );
        }
        fail!(
            "There is no database in {folder}, and it is not a command either. To make a database: \
             staticdb <folder>... new"
        );
    }

    let database = Database::open_with(folders, options).await?;
    let first = Path::new(&names[0]);
    let name = first.file_name().and_then(|name| name.to_str());
    let mut shell = Shell {
        database: &database,
        name: name.unwrap_or(&names[0]).trim_end_matches(".toml"),
        is_json,
        is_typed: line.is_empty() && io::stdin().is_terminal(),
        input: &mut io::stdin().lock(),
        output: &mut io::stdout().lock(),
        waiting: None,
    };
    let hint = if words.len() > 1 { NEEDS_QUOTES } else { "" };
    let result = if is_new {
        shell.say("made a new database")
    } else if line.is_empty() {
        shell.ask().await
    } else {
        shell.once(&line, hint).await
    };
    database.close().await;
    result
}
