//! Interactive prompts. Questions go to stderr so stdout stays clean.

use std::io::{self, BufRead, Write};

use anyhow::Result;

use crate::error::{Exit, failure};

fn read_line() -> Result<String> {
    let mut s = String::new();
    io::stdin().lock().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

pub fn confirm(question: &str) -> Result<bool> {
    // It may show a plan, whose names come from a file or a terminal.
    eprint!("{} [y/N] ", super::human::printable(question));
    io::stderr().flush()?;
    Ok(matches!(read_line()?.to_lowercase().as_str(), "y" | "yes"))
}

pub fn ask(prompt: &str) -> Result<String> {
    eprint!("{prompt}: ");
    io::stderr().flush()?;
    read_line()
}

/// Shows a numbered list and returns the chosen index.
pub fn choose(title: &str, items: &[String]) -> Result<usize> {
    eprintln!("{title}");
    for (i, item) in items.iter().enumerate() {
        eprintln!("  {:>2}) {item}", i + 1);
    }
    let answer = ask("Number")?;
    match answer.parse::<usize>() {
        Ok(n) if (1..=items.len()).contains(&n) => Ok(n - 1),
        _ => Err(failure(Exit::Error, format!("'{answer}' is not a number from the list"))),
    }
}

/// Picks one of the snapshot `names`, or asks for a new one.
pub fn choose_save_name(names: Vec<String>) -> Result<String> {
    let mut items = names;
    let existing = items.len();
    items.push("(new snapshot)".into());
    let i = choose("Save to which snapshot?", &items)?;
    if i < existing { Ok(items[i].clone()) } else { ask("New snapshot name") }
}

pub fn choose_snapshot(names: Vec<String>) -> Result<String> {
    let items = names;
    if items.is_empty() {
        return Err(failure(Exit::NotFound, "no snapshots yet"));
    }
    let i = choose("Restore which snapshot?", &items)?;
    Ok(items[i].clone())
}
