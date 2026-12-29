//! Command-line shell for StaticDB.
//!
//! `staticdb <folder>... <command>` runs one command, and without a command, it asks for them. Everything
//! that a command does is in [`commands`].

mod commands;
mod objects;

use std::env;
use std::error::Error;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use staticdb_store::{Database, Folder, Options};

use commands::{help, is_command, run, words};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn main() -> ExitCode {
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    let result = runtime.map_err(Into::into);
    match result.and_then(|runtime| runtime.block_on(start())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("{problem}");
            ExitCode::FAILURE
        }
    }
}

async fn start() -> Result<()> {
    let arguments = env::args_os().skip(1).map(|word| word.into_string());
    let mut folders = arguments
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|word| format!("{} is not text", word.display()))?;
    // The folders come first, and end where the command begins.
    let end = folders.iter().position(|word| is_command(word));
    let mut command = folders.split_off(end.unwrap_or(folders.len()));
    if folders.is_empty() || folders == ["--help"] || command == ["help"] {
        return say(&help());
    }

    let has_database = |folder: &String| Path::new(folder).join("STORE").exists();
    let is_new = command == ["new"];
    if is_new && let Some(folder) = folders.iter().find(|folder| has_database(folder)) {
        return Err(format!("there is a database in {folder} already").into());
    }
    // Without this, a wrong word would make a new folder.
    if !is_new && let Some(folder) = folders.iter().find(|folder| !has_database(folder)) {
        let problem = format!(
            "there is no database in {folder}, and it is not a command either. To make a database: \
             staticdb <folder>... new"
        );
        return Err(problem.into());
    }
    if command.first().is_some_and(|word| word == "put")
        && let Some(object) = command.last_mut().filter(|word| *word == "-")
    {
        *object = io::read_to_string(io::stdin())?;
    }

    let database = Database::open_with(folders.iter().map(Folder::new), Options::default()).await?;
    let result = if is_new {
        say("made a new database")
    } else if command.is_empty() {
        shell(&database).await
    } else {
        let answer = run(&database, &command).await;
        answer.and_then(|answer| say(&answer))
    };
    database.close().await;
    result
}

/// Asks for commands until there are no more. If they come from a file, it ends at the first one that
/// fails.
async fn shell(database: &Database) -> Result<()> {
    let is_typed = io::stdin().is_terminal();
    if is_typed {
        say("`help` shows all commands, and `quit` ends.")?;
    }
    let mut line = String::with_capacity(256);
    for number in 1.. {
        if is_typed {
            print!("> ");
            io::stdout().flush()?;
        }
        line.clear();
        let is_end = io::stdin().read_line(&mut line)? == 0;
        let command = words(&line);
        if is_end || matches!(&command, Ok(command) if command == &["quit"]) {
            break;
        }
        let result = match command {
            Ok(command) if command.is_empty() => continue,
            Ok(command) => run(database, &command).await,
            Err(problem) => Err(problem),
        };
        match result {
            Ok(answer) => say(&answer)?,
            Err(problem) if is_typed => eprintln!("{problem}"),
            Err(problem) => return Err(format!("line {number}: {problem}").into()),
        }
    }
    Ok(())
}

/// Unlike `println!`, this does not panic if nobody listens any more.
fn say(answer: &str) -> Result<()> {
    Ok(writeln!(io::stdout(), "{answer}")?)
}
