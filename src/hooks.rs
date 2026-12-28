//! Claude Code: turning the hooks on and off for a repo, and running them.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};

use crate::repo;
use crate::server::{self, Event, Request};

/// Personal settings, which Claude Code keeps out of git. Whoever clones the repo doesn't
/// get hooks for a program they may not have.
const SETTINGS: &str = ".claude/settings.local.json";

/// The hook, the longest that Claude Code waits for it in seconds, and whether it waits.
const EVENTS: [(&str, u64, bool); 5] = [
    ("SessionStart", 20, false),
    ("UserPromptSubmit", 3, true),
    ("PostToolBatch", 5, true),
    ("Stop", 12, true),
    ("SessionEnd", 1, true),
];

pub fn on(root: &Path) -> Result<()> {
    ensure!(root.join(".git").exists(), "this is not a git repo");
    let path = root.join(SETTINGS);
    let mut settings = read(&path)?;
    remove(&mut settings);
    let exe = std::env::current_exe()?;
    let exe = exe
        .to_str()
        .context("the path of this program isn't valid text")?;
    let hooks = settings.entry("hooks").or_insert_with(|| json!({}));
    let hooks = hooks
        .as_object_mut()
        .context("\"hooks\" in the settings is not an object")?;
    for (event, timeout, wait) in EVENTS {
        let mut hook = json!({
            "type": "command", "command": exe, "args": ["hook"], "timeout": timeout,
        });
        if !wait {
            hook["async"] = json!(true);
        }
        let entries = hooks.entry(event).or_insert_with(|| json!([]));
        let entries = entries
            .as_array_mut()
            .context("a hook in the settings is not a list")?;
        entries.push(json!({"hooks": [hook]}));
    }
    write(&path, &settings)?;
    println!("Warnings are on for Claude Code in {}.", root.display());
    println!("They start with the next session. The hooks are in {SETTINGS}.");
    if repo::git(root, &["check-ignore", "-q", SETTINGS]).is_err() {
        println!("Git doesn't ignore that file here, so leave it out of your commits.");
    }
    Ok(())
}

pub fn off(root: &Path) -> Result<()> {
    let path = root.join(SETTINGS);
    let mut settings = read(&path)?;
    if !remove(&mut settings) {
        println!("Warnings were not on in {}.", root.display());
        return Ok(());
    }
    if settings.is_empty() && !path.is_symlink() {
        fs::remove_file(&path)?;
    } else {
        write(&path, &settings)?;
    }
    println!("Warnings are off in {}.", root.display());
    Ok(())
}

fn read(path: &Path) -> Result<Map<String, Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
    };
    serde_json::from_str(&text).with_context(|| format!("{} is not valid JSON", path.display()))
}

fn write(path: &Path, settings: &Map<String, Value>) -> Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    let text = serde_json::to_string_pretty(settings)? + "\n";
    // Written next to the file and then moved over it, so that a full disk or a crash
    // never leaves half of it. If it is a link, the file it points to is the one.
    let path = path.canonicalize().unwrap_or(path.to_path_buf());
    let new = path.with_extension(format!("json.{}", std::process::id()));
    let result = fs::write(&new, text)
        .and_then(|()| match fs::metadata(&path) {
            Ok(old) => fs::set_permissions(&new, old.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| fs::rename(&new, &path));
    if result.is_err() {
        let _ = fs::remove_file(&new);
    }
    result.with_context(|| format!("could not write {}", path.display()))
}

/// Takes our hooks out and leaves everyone else's. Says whether there were any.
fn remove(settings: &mut Map<String, Value>) -> bool {
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut found = false;
    for entries in hooks.values_mut().filter_map(Value::as_array_mut) {
        entries.retain_mut(|entry| {
            let Some(list) = entry.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            let before = list.len();
            list.retain(|hook| !is_ours(hook));
            found |= list.len() < before;
            list.len() == before || !list.is_empty()
        });
    }
    if found {
        hooks.retain(|_, entries| entries.as_array().is_none_or(|e| !e.is_empty()));
        if hooks.is_empty() {
            settings.remove("hooks");
        }
    }
    found
}

fn is_ours(hook: &Value) -> bool {
    let command = hook["command"].as_str().unwrap_or("");
    Path::new(command)
        .file_stem()
        .is_some_and(|name| name == "wehavethat")
        && hook["args"] == json!(["hook"])
}

/// Handles one hook call: its input is on stdin, and what we print goes to the agent.
pub fn run() -> Result<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let input: Value = serde_json::from_str(&input)?;
    let name = input["hook_event_name"].as_str().unwrap_or("");
    let (event, patience) = match name {
        "SessionStart" => (Event::Start, 15),
        // What changed while the user was typing isn't the agent's work.
        "UserPromptSubmit" => (Event::Start, 1),
        "PostToolBatch" => (Event::Batch, 3),
        "Stop" => (Event::Stop, 10),
        "SessionEnd" => (Event::End, 1),
        _ => return Ok(()),
    };
    let Some(root) = root(&input) else {
        return Ok(());
    };
    let mut request = Request {
        build: server::build_id(),
        event,
        session: input["session_id"].as_str().unwrap_or("").to_string(),
        agent: input["agent_id"].as_str().unwrap_or("").to_string(),
        root,
        edited: vec![],
        commands: vec![],
        may_edit: false,
    };
    for call in input["tool_calls"].as_array().into_iter().flatten() {
        let tool = call["tool_name"].as_str().unwrap_or("");
        if matches!(
            tool,
            "Read" | "Grep" | "Glob" | "WebFetch" | "WebSearch" | "ToolSearch"
        ) {
            continue;
        }
        request.may_edit = true;
        let input = &call["tool_input"];
        if let Some(path) = input["file_path"].as_str() {
            let path = Path::new(path);
            request
                .edited
                .push(path.canonicalize().unwrap_or(path.to_path_buf()));
        }
        request
            .commands
            .extend(input["command"].as_str().map(String::from));
    }
    let mut response = server::ask(&request, Duration::from_secs(patience));
    if response.is_none() && matches!(event, Event::Start | Event::Batch) {
        // Not running, or running an older build. Without a model there is nothing to run.
        if !crate::engine::model_path()?.exists() || !server::start()? {
            return Ok(());
        }
        // From here on it can tell what is new.
        request.event = Event::Start;
        response = server::ask(&request, Duration::from_secs(1));
    }
    if let Some(message) = response.and_then(|r| r.message) {
        let output = json!({
            "hookSpecificOutput": {"hookEventName": name, "additionalContext": message},
        });
        println!("{output}");
    }
    Ok(())
}

/// The folder to look at: the repo the hooks are on in, or a worktree of it if the agent
/// is in one.
fn root(input: &Value) -> Option<PathBuf> {
    let cwd = Path::new(input["cwd"].as_str()?);
    let project = std::env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from);
    let project = repo::root_of(project.as_deref().unwrap_or(cwd)).ok()?;
    let here = repo::root_of(cwd).unwrap_or(project.clone());
    let same = git_dir(&here).is_some_and(|dir| Some(dir) == git_dir(&project));
    let root = if same { here } else { project };
    root.join(".git").exists().then_some(root)
}

/// The .git folder, which all worktrees of a repo share.
fn git_dir(root: &Path) -> Option<PathBuf> {
    let git = root.join(".git");
    if git.is_dir() {
        return git.canonicalize().ok();
    }
    // In a worktree it is a file: "gitdir: /repo/.git/worktrees/name".
    let text = fs::read_to_string(git).ok()?;
    let dir = root.join(text.strip_prefix("gitdir:")?.trim());
    dir.parent()?.parent()?.canonicalize().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ours() -> Value {
        json!({"type": "command", "command": "/usr/bin/wehavethat", "args": ["hook"]})
    }

    #[test]
    fn removing_leaves_other_hooks() {
        let theirs = json!({"type": "command", "command": "prettier"});
        let mut settings = json!({
            "model": "opus",
            "hooks": {
                "Stop": [{"hooks": [ours()]}],
                "PostToolBatch": [{"hooks": [theirs, ours()]}, {"hooks": [ours()]}],
            },
        });
        let settings = settings.as_object_mut().unwrap();
        assert!(remove(settings));
        assert_eq!(
            settings["hooks"],
            json!({"PostToolBatch": [{"hooks": [theirs]}]})
        );
        assert!(!remove(settings));
        assert_eq!(settings["model"], "opus");
    }

    #[test]
    fn nothing_left_after_removing_only_ours() {
        let mut settings = json!({"hooks": {"Stop": [{"hooks": [ours()]}]}});
        let settings = settings.as_object_mut().unwrap();
        assert!(remove(settings));
        assert!(settings.is_empty());
    }
}
