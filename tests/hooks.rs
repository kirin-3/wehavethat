//! Runs the real program the way Claude Code does, model included. The model has to be
//! downloaded (`wehavethat index` does that), so these only run when asked for:
//! `cargo test --release -- --ignored`

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const SIZES: &str = r#"
def format_size(size):
    """Show a number of bytes the way people read it."""
    value = float(size)
    for unit in ("B", "KB", "MB", "GB"):
        if value < 1024:
            return f"{value:.1f} {unit}"
        value /= 1024
    return f"{value:.1f} TB"
"#;

const COPY: &str = r#"
def human_bytes(n):
    amount = float(n)
    for suffix in ["B", "KB", "MB", "GB"]:
        if amount < 1024:
            return f"{amount:.1f} {suffix}"
        amount = amount / 1024
    return f"{amount:.1f} TB"
"#;

const UNRELATED: &str = r#"
def newest_first(rows, limit):
    rows = [row for row in rows if row.published]
    rows.sort(key=lambda row: row.published, reverse=True)
    return rows[:limit]
"#;

/// A repo with its own server.
struct Repo {
    root: PathBuf,
    run: PathBuf,
}

impl Repo {
    fn new(name: &str) -> Self {
        // Short, because the path of a socket can only have about 100 characters.
        let base = PathBuf::from(format!("/tmp/whv-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = Self {
            root: base.join("repo"),
            run: base.join("run"),
        };
        fs::create_dir_all(&repo.root).unwrap();
        fs::create_dir_all(&repo.run).unwrap();
        let git = Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&repo.root)
            .status();
        assert!(git.unwrap().success());
        repo.write("sizes.py", SIZES);
        repo.program(&["index"], None);
        repo
    }

    fn write(&self, file: &str, code: &str) {
        fs::write(self.root.join(file), code).unwrap();
    }

    fn program(&self, args: &[&str], input: Option<Value>) -> String {
        let mut child = Command::new(env!("CARGO_BIN_EXE_wehavethat"))
            .args(args)
            .current_dir(&self.root)
            .env("XDG_RUNTIME_DIR", &self.run)
            .env("CLAUDE_PROJECT_DIR", &self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(input.unwrap_or_default().to_string().as_bytes())
            .unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn hook(&self, event: &str, session: &str, calls: Value) -> String {
        let input = json!({
            "session_id": session, "cwd": self.root, "hook_event_name": event, "tool_calls": calls,
        });
        let out = self.program(&["hook"], Some(input));
        if out.is_empty() {
            return out;
        }
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["hookSpecificOutput"]["hookEventName"], event);
        out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn start(&self, session: &str) {
        self.hook("SessionStart", session, json!([]));
    }

    /// One batch, and the ones after it until something comes back, as a slow machine
    /// can need longer than one hook waits.
    fn batch(&self, session: &str, tool: &str, input: Value) -> String {
        let mut out = self.hook(
            "PostToolBatch",
            session,
            json!([{"tool_name": tool, "tool_input": input}]),
        );
        if out.is_empty() {
            out = self.hook("Stop", session, json!([]));
        }
        out
    }

    fn edits(&self, session: &str, file: &str) -> String {
        self.batch(session, "Edit", json!({"file_path": self.root.join(file)}))
    }

    fn runs(&self, session: &str, command: &str) -> String {
        self.batch(session, "Bash", json!({"command": command}))
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        // A request from another build makes the server stop.
        if let Ok(mut socket) =
            std::os::unix::net::UnixStream::connect(self.run.join("wehavethat.sock"))
        {
            let bye = json!({"build": "", "event": "stop", "session": "", "root": ""});
            let _ = writeln!(socket, "{bye}");
        }
        let _ = fs::remove_dir_all(self.root.parent().unwrap());
    }
}

#[test]
#[ignore = "needs the model"]
fn warns_once_about_a_copy() {
    let repo = Repo::new("once");
    repo.start("a");
    repo.write("other.py", UNRELATED);
    assert_eq!(repo.edits("a", "other.py"), "");
    repo.write("report.py", COPY);
    let message = repo.edits("a", "report.py");
    assert!(
        message.contains("New: human_bytes (report.py:2)"),
        "{message}"
    );
    assert!(
        message.contains("Existing: format_size (sizes.py:2)"),
        "{message}"
    );
    assert!(message.contains("value /= 1024"), "{message}");
    // The pair is known now, also after another edit.
    repo.write("report.py", &COPY.replace("1024", "1000"));
    assert_eq!(repo.edits("a", "report.py"), "");
}

#[test]
#[ignore = "needs the model"]
fn sees_what_a_command_wrote() {
    let repo = Repo::new("bash");
    repo.start("a");
    repo.write("report.py", COPY);
    assert!(
        repo.runs("a", "python make_report.py")
            .contains("human_bytes")
    );
}

#[test]
#[ignore = "needs the model"]
fn keeps_sessions_apart() {
    let repo = Repo::new("apart");
    repo.start("a");
    repo.start("b");
    repo.write("report.py", COPY);
    assert_eq!(repo.runs("b", "ls"), "");
    assert!(repo.edits("a", "report.py").contains("human_bytes"));
    assert_eq!(repo.runs("b", "ls"), "");
}

#[test]
#[ignore = "needs the model"]
fn an_intended_copy_is_left_alone() {
    let repo = Repo::new("mark");
    repo.start("a");
    repo.write("report.py", &format!("# wehavethat: intended{COPY}"));
    assert_eq!(repo.edits("a", "report.py"), "");
}

#[test]
#[ignore = "needs the model"]
fn without_a_server_the_agent_just_goes_on() {
    let repo = Repo::new("down");
    repo.write("report.py", COPY);
    let started = Instant::now();
    assert_eq!(
        repo.hook(
            "PostToolBatch",
            "a",
            json!([{"tool_name": "Bash", "tool_input": {}}])
        ),
        ""
    );
    assert_eq!(repo.hook("Stop", "a", json!([])), "");
    assert!(started.elapsed() < Duration::from_secs(6));
    // That call started the server, so the next copy is found.
    repo.write("report2.py", &COPY.replace("human_bytes", "bytes_text"));
    assert!(repo.runs("a", "ls").contains("bytes_text"));
}

#[test]
#[ignore = "needs the model"]
fn on_and_off_keep_other_settings() {
    let repo = Repo::new("onoff");
    fs::create_dir_all(repo.root.join(".claude")).unwrap();
    let settings = r#"{"model": "opus", "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "say done"}]}]}}"#;
    repo.write(".claude/settings.local.json", settings);
    repo.program(&["on"], None);
    repo.program(&["on"], None);
    let read = || -> Value {
        serde_json::from_str(
            &fs::read_to_string(repo.root.join(".claude/settings.local.json")).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(read()["hooks"]["Stop"].as_array().unwrap().len(), 2);
    assert_eq!(
        read()["hooks"]["PostToolBatch"].as_array().unwrap().len(),
        1
    );
    repo.program(&["off"], None);
    assert_eq!(read(), serde_json::from_str::<Value>(settings).unwrap());
}

#[test]
#[ignore = "needs the model"]
fn a_server_that_cannot_start_costs_little_time() {
    let mut repo = Repo::new("broken");
    let run = std::mem::replace(&mut repo.run, PathBuf::from("/proc/nowhere"));
    let started = Instant::now();
    assert_eq!(
        repo.hook(
            "PostToolBatch",
            "a",
            json!([{"tool_name": "Bash", "tool_input": {}}])
        ),
        ""
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    repo.run = run;
}

#[test]
#[ignore = "needs the model"]
fn what_changed_between_turns_is_not_the_agents() {
    let repo = Repo::new("turns");
    repo.start("a");
    repo.write("report.py", COPY);
    assert_eq!(repo.hook("UserPromptSubmit", "a", json!([])), "");
    assert_eq!(repo.runs("a", "git status"), "");
}

#[test]
#[ignore = "needs the model"]
fn off_keeps_a_linked_settings_file() {
    let repo = Repo::new("link");
    fs::create_dir_all(repo.root.join(".claude")).unwrap();
    repo.write("mine.json", "{}\n");
    let link = repo.root.join(".claude/settings.local.json");
    std::os::unix::fs::symlink(repo.root.join("mine.json"), &link).unwrap();
    repo.program(&["on"], None);
    assert!(link.is_symlink());
    assert!(
        fs::read_to_string(repo.root.join("mine.json"))
            .unwrap()
            .contains("PostToolBatch")
    );
    repo.program(&["off"], None);
    assert!(link.is_symlink());
    assert_eq!(fs::read_to_string(&link).unwrap(), "{}\n");
}
