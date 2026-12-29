//! wehavethat tells an AI coding agent when it writes a function the repo already has.

mod embed;
mod engine;
mod hooks;
mod matcher;
mod parse;
mod repo;
mod report;
mod server;
mod store;

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Result, bail};

use crate::engine::{Engine, Vectors};
use crate::parse::Func;
use crate::repo::Tree;

const HELP: &str = "\
wehavethat tells an AI coding agent when it writes a function the repo already has.

Run it inside a repo:
  wehavethat index          Read every function. Do this once; it carries on if stopped.
  wehavethat scan           List the functions in the repo that repeat each other.
  wehavethat check          Check the changes that aren't committed yet.
  wehavethat check A..B     Check what commit B added since commit A.
  wehavethat on             Turn on the warnings for Claude Code in this repo.
  wehavethat off            Turn them off again.

Add --json to scan or check for output that a program can read.
Paths in .wehavethatignore are left out, and so are tests. To leave out one function,
write the comment `wehavethat: intended` above it.";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let before = args.len();
    args.retain(|a| a != "--json");
    let json = args.len() < before;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["index"] => index(),
        ["scan"] => scan(json),
        ["check"] => check(None, json),
        ["check", range] => check(Some(range), json),
        ["on"] => index().and_then(|()| hooks::on(&here()?)),
        ["off"] => here().and_then(|root| hooks::off(&root)),
        // These two are for the hooks. They never get in the agent's way with an error.
        ["hook"] => {
            let _ = hooks::run();
            Ok(())
        }
        ["serve"] => server::socket_path().and_then(|socket| server::serve(&socket)),
        ["--version" | "-V"] => {
            println!("wehavethat {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        [] | ["help" | "--help" | "-h"] => {
            println!("{HELP}");
            Ok(())
        }
        _ => {
            eprintln!("{HELP}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("wehavethat: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Unlike `println!`, this doesn't mind when the reader has gone, as in `| head`.
fn print(text: &str) {
    let _ = std::io::stdout().write_all(text.as_bytes());
}

fn here() -> Result<std::path::PathBuf> {
    repo::root_of(Path::new("."))
}

fn eligible(tree: &Tree) -> Vec<Arc<Func>> {
    tree.funcs()
        .filter(|f| matcher::eligible(f))
        .cloned()
        .collect()
}

/// Gives every function a vector, and shows how far it is.
fn embed(funcs: &[Arc<Func>]) -> Result<Vectors> {
    let mut engine = Engine::open()?;
    let mut vectors = engine.stored(funcs.iter())?;
    if !engine::missing(funcs.iter().cloned(), &vectors).is_empty() {
        engine::fetch_model()?;
    }
    let started = std::time::Instant::now();
    let terminal = std::io::stderr().is_terminal();
    engine.embed_all(funcs.iter().cloned(), &mut vectors, |done, all| {
        if terminal {
            eprint!("\rReading functions: {done} of {all} ");
            let _ = std::io::stderr().flush();
        }
        if done == all {
            let end = if terminal { "\n" } else { "" };
            eprintln!(
                "{end}Read {all} new functions in {:.0?}.",
                started.elapsed()
            );
        }
    })?;
    engine.drop_unused()?;
    Ok(vectors)
}

fn index() -> Result<()> {
    let mut tree = Tree::default();
    tree.refresh(&here()?);
    let funcs = eligible(&tree);
    embed(&funcs)?;
    println!("The index is up to date: {} functions.", funcs.len());
    Ok(())
}

fn scan(json: bool) -> Result<()> {
    let mut tree = Tree::default();
    tree.refresh(&here()?);
    let funcs = eligible(&tree);
    let groups = matcher::scan(&funcs, &embed(&funcs)?);
    if json {
        print(&format!("{}\n", report::groups_json(&groups)));
    } else {
        print(&report::groups(&groups));
        print(&format!(
            "{} groups in {} functions.\n",
            groups.len(),
            funcs.len()
        ));
    }
    Ok(())
}

fn check(range: Option<&str>, json: bool) -> Result<()> {
    let root = here()?;
    let (from, to) = match range {
        None => (repo::head(&root)?, None),
        Some(range) => match range.split_once("..") {
            Some((from, to)) if !from.is_empty() && !to.starts_with('.') => {
                let to = if to.is_empty() { "HEAD" } else { to };
                (repo::split(&root, from, to), Some(to))
            }
            _ => bail!("write the range as A..B, like main..my-branch"),
        },
    };
    let mut tree = Tree::default();
    match to {
        Some(commit) => tree = Tree::at_commit(&root, commit)?,
        None => {
            tree.refresh(&root);
        }
    }
    let changes = repo::changes(&root, &from, to, &tree)?;
    let mut fresh = repo::fresh(&changes);
    fresh.retain(|f| matcher::eligible(&f.func));
    let funcs = eligible(&tree);
    let matches = if fresh.is_empty() {
        vec![]
    } else {
        let before = fresh.iter().filter_map(|f| f.before.clone());
        let vectors = embed(&funcs.iter().cloned().chain(before).collect::<Vec<_>>())?;
        let mut engine = Engine::open()?;
        matcher::find(&fresh, &funcs, &vectors, &mut |parts| {
            engine::fetch_model()?;
            let mut vectors = Vectors::new();
            engine.embed_all(parts.into_iter(), &mut vectors, |_, _| {})?;
            Ok(vectors)
        })?
    };
    if json {
        print(&format!("{}\n", report::matches_json(&matches)));
    } else {
        print(&report::matches(&matches));
        print(&format!(
            "{} of {} new functions look like an existing one.\n",
            matches.len(),
            fresh.len()
        ));
    }
    Ok(())
}
