//! What the agent and the user get to read.

use serde_json::{Value, json};

use crate::matcher::{Group, Match};
use crate::parse::Func;

/// Longer functions are cut, because the agent can open the file.
const MAX_LINES: usize = 40;
/// More pairs than this at once would bury the ones that matter.
const MAX_PAIRS: usize = 3;

fn place(func: &Func) -> String {
    let dot = if func.owner.is_empty() { "" } else { "." };
    format!(
        "{}{dot}{} ({}:{})",
        func.owner, func.name, func.path, func.line
    )
}

/// The text for the agent, or `None` if there is nothing to say.
pub fn message(matches: &[Match]) -> Option<String> {
    if matches.is_empty() {
        return None;
    }
    let mut out = String::from("wehavethat: this repo may already have what you just wrote.\n");
    for m in matches.iter().take(MAX_PAIRS) {
        out += &format!("\nNew: {}\nExisting: {}\n", place(&m.func), place(&m.like));
        let lines: Vec<_> = m.like.code.lines().collect();
        out += &format!("```\n{}\n", lines[..lines.len().min(MAX_LINES)].join("\n"));
        if lines.len() > MAX_LINES {
            out += &format!("... {} more lines\n", lines.len() - MAX_LINES);
        }
        out += "```\n";
    }
    out += "\nIf the existing function does the same job, use it instead of a second copy, and \
            move it somewhere shared if you have to. If it doesn't, carry on.";
    Some(out)
}

pub fn print_matches(matches: &[Match]) {
    for m in matches {
        println!(
            "{}\n  like {}  {:.2}\n",
            place(&m.func),
            place(&m.like),
            m.score
        );
    }
}

pub fn print_groups(groups: &[Group]) {
    for group in groups {
        println!("{:.2}", group.score);
        for func in &group.funcs {
            println!("  {}", place(func));
        }
        println!();
    }
}

fn func_json(func: &Func) -> Value {
    json!({
        "path": *func.path, "line": func.line, "end": func.end,
        "name": func.name, "owner": func.owner, "code": func.code,
    })
}

pub fn matches_json(matches: &[Match]) -> Value {
    let one = |m: &Match| json!({"score": m.score, "new": func_json(&m.func), "existing": func_json(&m.like)});
    matches.iter().map(one).collect()
}

pub fn groups_json(groups: &[Group]) -> Value {
    let one = |g: &Group| json!({"score": g.score, "functions": g.funcs.iter().map(|f| func_json(f)).collect::<Value>()});
    groups.iter().map(one).collect()
}
