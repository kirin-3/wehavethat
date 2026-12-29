//! What the agent and the user get to read.

use serde_json::{Value, json};

use crate::matcher::{Group, Match};
use crate::parse::Func;

/// Longer functions are cut, because the agent can open the file.
const MAX_LINES: usize = 40;
const MAX_CHARS: usize = 2_000;
/// More than this many pairs are only named, and more than the second number only counted.
const SHOWN: usize = 3;
const NAMED: usize = 10;

fn place(func: &Func) -> String {
    let dot = if func.owner.is_empty() { "" } else { "." };
    format!(
        "{}{dot}{} ({}:{})",
        func.owner, func.name, func.path, func.line
    )
}

/// Where the new code is: a function, or some lines of it.
fn new_place(m: &Match) -> String {
    match &m.part {
        Some(part) => format!("lines {}-{} of {}", part.line, part.end, place(&m.func)),
        None => place(&m.func),
    }
}

/// The text for the agent, or `None` if there is nothing to say.
pub fn message(matches: &[Match]) -> Option<String> {
    if matches.is_empty() {
        return None;
    }
    let mut out = String::from("wehavethat: this repo may already have what you just wrote.\n");
    for m in matches.iter().take(SHOWN) {
        out += &format!("\nNew: {}\nExisting: {}\n", new_place(m), place(&m.like));
        out += &format!("```\n{}\n```\n", excerpt(&m.like.code));
    }
    if matches.len() > SHOWN {
        out += "\nAlso:\n";
    }
    for m in matches.iter().take(NAMED).skip(SHOWN) {
        out += &format!("{} is like {}\n", new_place(m), place(&m.like));
    }
    if matches.len() > NAMED {
        out += &format!("and {} more.\n", matches.len() - NAMED);
    }
    out += "\nIf the existing function does the same job, use it instead of a second copy, and \
            move it somewhere shared if you have to. If it doesn't, carry on.";
    Some(out)
}

fn excerpt(code: &str) -> String {
    let mut out = String::new();
    let all = code.lines().count();
    for (n, line) in code.lines().enumerate() {
        if n == MAX_LINES || out.len() + line.len() > MAX_CHARS {
            return out + &format!("... {} more lines", all - n);
        }
        out += line;
        out.push('\n');
    }
    out.trim_end().to_string()
}

pub fn matches(matches: &[Match]) -> String {
    let one = |m: &Match| {
        format!(
            "{}\n  is like {}  {:.2}\n\n",
            new_place(m),
            place(&m.like),
            m.score
        )
    };
    matches.iter().map(one).collect()
}

pub fn groups(groups: &[Group]) -> String {
    let mut out = String::new();
    for group in groups {
        out += &format!("{:.2}\n", group.score);
        for func in &group.funcs {
            out += &format!("  {}\n", place(func));
        }
        out.push('\n');
    }
    out
}

fn func_json(func: &Func) -> Value {
    json!({
        "path": *func.path, "line": func.line, "end": func.end,
        "name": func.name, "owner": func.owner, "code": func.code,
    })
}

pub fn matches_json(matches: &[Match]) -> Value {
    let one = |m: &Match| {
        let mut out = json!({
            "score": m.score, "new": func_json(&m.func), "existing": func_json(&m.like),
        });
        if let Some(part) = &m.part {
            out["part"] = json!({"line": part.line, "end": part.end, "code": part.code});
        }
        out
    };
    matches.iter().map(one).collect()
}

pub fn groups_json(groups: &[Group]) -> Value {
    let one = |g: &Group| json!({"score": g.score, "functions": g.funcs.iter().map(|f| func_json(f)).collect::<Value>()});
    groups.iter().map(one).collect()
}
