//! The small server that the hooks talk to. It keeps the model and the functions of each
//! repo in memory, notices what changed after every batch of tool calls, and answers with
//! a message for the agent or with nothing.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::engine::{self, Engine, Vectors};
use crate::matcher::{self, Match};
use crate::parse::Func;
use crate::repo::{self, Change, File, Tree};
use crate::report;

/// The server stops after this long without a hook.
const IDLE: Duration = Duration::from_secs(60 * 60);
/// A session that never said it ended is forgotten after this long.
const SESSION_LOST: Duration = Duration::from_secs(12 * 60 * 60);
/// A subagent that was quiet for this long is done.
const AGENT_QUIET: Duration = Duration::from_secs(10 * 60);
/// A session that was quiet for this long no longer counts as working in the folder.
const SESSION_QUIET: Duration = Duration::from_secs(30 * 60);
/// Claude Code puts longer texts into a file, where the agent may not look.
const MAX_MESSAGE: usize = 9_500;
/// More new functions than this at once come from a tool, not from an agent's own typing.
const MAX_FRESH: usize = 60;
/// More missing vectors than this are left to `wehavethat index`.
const MAX_FILL: usize = 500;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Event {
    /// A session started: remember what the repo looks like now.
    Start,
    /// A batch of tool calls finished.
    Batch,
    /// The agent is about to stop: hand over what is still waiting.
    Stop,
    /// The session ended.
    End,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Request {
    /// Which build of the program is asking.
    pub build: String,
    pub event: Event,
    pub session: String,
    /// The subagent, or "" for the main one.
    #[serde(default)]
    pub agent: String,
    pub root: PathBuf,
    /// Files that the tool calls named as the ones they edit.
    #[serde(default)]
    pub edited: Vec<PathBuf>,
    /// The commands that ran, if any. They can change files without saying which.
    #[serde(default)]
    pub commands: Vec<String>,
    /// Some tool ran that may have changed files.
    #[serde(default)]
    pub may_edit: bool,
}

#[derive(Serialize, Deserialize, Default, Debug)]
pub struct Response {
    #[serde(default)]
    pub message: Option<String>,
}

struct Session {
    seen: Instant,
    /// Pairs this session was told about.
    shown: HashSet<(String, String)>,
    /// Messages that were ready only after the hook had stopped waiting.
    waiting: Vec<String>,
    /// Batches that are being worked on right now.
    running: usize,
    /// When each of its agents was last seen.
    agents: HashMap<String, Instant>,
}

impl Session {
    /// As many of the waiting messages as fit. The rest comes with the next hook.
    fn take(&mut self) -> Response {
        let mut message = String::new();
        while let Some(next) = self.waiting.first() {
            if !message.is_empty() && message.len() + next.len() > MAX_MESSAGE {
                break;
            }
            if !message.is_empty() {
                message += "\n\n";
            }
            message += &self.waiting.remove(0);
        }
        Response {
            message: (!message.is_empty()).then_some(message),
        }
    }
}

struct Repo {
    tree: Tree,
    sessions: HashMap<String, Session>,
    /// Changed files that no session has answered for yet, with what they were before.
    unclaimed: BTreeMap<String, Option<Arc<File>>>,
}

struct Server {
    build: String,
    engine: Mutex<Engine>,
    vectors: Mutex<Vectors>,
    repos: Mutex<HashMap<PathBuf, Arc<Mutex<Repo>>>>,
    /// Hooks that need the model now. Indexing in the background lets them go first.
    urgent: AtomicUsize,
    last_used: Mutex<Instant>,
}

/// A panic in one request must not take the others down.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs until nobody has used it for a while.
pub fn serve(socket: &Path) -> Result<()> {
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Held as long as the process lives, so that only one server runs.
    let guard = std::fs::File::create(socket.with_extension("lock"))?;
    if guard.try_lock().is_err() {
        return Ok(());
    }
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)
        .with_context(|| format!("could not listen on {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;

    let server = Arc::new(Server {
        build: build_id(),
        engine: Mutex::new(Engine::open()?),
        vectors: Mutex::default(),
        repos: Mutex::default(),
        urgent: AtomicUsize::new(0),
        last_used: Mutex::new(Instant::now()),
    });
    let (watched, path) = (server.clone(), socket.to_path_buf());
    std::thread::spawn(move || {
        while lock(&watched.last_used).elapsed() < IDLE {
            std::thread::sleep(Duration::from_secs(60));
        }
        let _ = std::fs::remove_file(path);
        std::process::exit(0);
    });
    for stream in listener.incoming().flatten() {
        let server = server.clone();
        std::thread::spawn(move || server.answer(stream));
    }
    Ok(())
}

impl Server {
    fn answer(self: Arc<Self>, stream: UnixStream) {
        let mut line = String::new();
        if BufReader::new(&stream).read_line(&mut line).is_err() {
            return;
        }
        let Ok(request) = serde_json::from_str::<Request>(&line) else {
            return;
        };
        if request.build != self.build {
            // The program was updated. The next hook starts the new one.
            std::process::exit(0);
        }
        *lock(&self.last_used) = Instant::now();
        let response = self.handle(&request).unwrap_or_default();
        let mut bytes = serde_json::to_vec(&response).unwrap_or_default();
        bytes.push(b'\n');
        let sent = (&stream).write_all(&bytes);
        // The hook gave up waiting. The next one gets the message.
        if let (Err(_), Some(message)) = (sent, response.message) {
            let repo = self.repo(&request.root);
            if let Some(session) = lock(&repo).sessions.get_mut(&request.session) {
                session.waiting.push(message);
            }
        }
    }

    fn repo(&self, root: &Path) -> Arc<Mutex<Repo>> {
        let mut repos = lock(&self.repos);
        let new = || {
            Arc::new(Mutex::new(Repo {
                tree: Tree::default(),
                sessions: HashMap::new(),
                unclaimed: BTreeMap::new(),
            }))
        };
        repos.entry(root.to_path_buf()).or_insert_with(new).clone()
    }

    fn handle(self: &Arc<Self>, request: &Request) -> Result<Response> {
        let repo = self.repo(&request.root);
        match request.event {
            Event::Start => {
                lock(&repo).start(request);
                self.fill(repo);
                Ok(Response::default())
            }
            Event::Batch => self.batch(request, &repo),
            Event::Stop => Ok(self.stop(request, &repo)),
            Event::End => {
                let mut ended = lock(&repo);
                ended.sessions.remove(&request.session);
                ended.unclaimed.clear();
                drop(ended);
                self.forget();
                Ok(Response::default())
            }
        }
    }

    /// Lets go of repos that nobody works in any more.
    fn forget(&self) {
        let mut repos = lock(&self.repos);
        repos.retain(|_, repo| {
            let mut repo = lock(repo);
            repo.sessions.retain(|_, s| s.seen.elapsed() < SESSION_LOST);
            !repo.sessions.is_empty()
        });
        if repos.is_empty() {
            lock(&self.vectors).clear();
        }
    }

    fn batch(self: &Arc<Self>, request: &Request, repo: &Arc<Mutex<Repo>>) -> Result<Response> {
        let (fresh, all) = {
            let mut repo = lock(repo);
            if !repo.sessions.contains_key(&request.session) {
                // The server came up in the middle of the session. What changed before
                // can't be told apart from what was there, so start from here.
                repo.start(request);
                drop(repo);
                self.fill(self.repo(&request.root));
                return Ok(Response::default());
            }
            let changes = repo.claim(request);
            let mut fresh = repo::fresh(&changes);
            fresh.retain(|f| matcher::eligible(&f.func));
            if fresh.len() > MAX_FRESH {
                fresh.clear();
            }
            let all: Vec<_> = repo
                .tree
                .funcs()
                .filter(|f| matcher::eligible(f))
                .cloned()
                .collect();
            repo.session(request).running += 1;
            (fresh, all)
        };
        let matches = self.search(&fresh, &all);
        let mut guard = lock(repo);
        let session = guard.session(request);
        session.running -= 1;
        let mut matches = matches?;
        matches.retain(|m| session.shown.insert(m.pair()));
        session.waiting.extend(report::message(&matches));
        let response = session.take();
        drop(guard);
        if fresh.is_empty() {
            // Code can also come from a git pull. It has to be in the index too.
            self.fill(repo.clone());
        }
        Ok(response)
    }

    fn search(&self, fresh: &[repo::Fresh], all: &[Arc<Func>]) -> Result<Vec<Match>> {
        if fresh.is_empty() {
            return Ok(vec![]);
        }
        let needed = fresh
            .iter()
            .flat_map(|f| [Some(&f.func), f.before.as_ref()]);
        let needed: Vec<_> = needed.flatten().cloned().collect();
        let mut vectors = Vectors::new();
        self.urgent.fetch_add(1, Ordering::SeqCst);
        let result = lock(&self.engine).embed_all(needed.into_iter(), &mut vectors, |_, _| {});
        self.urgent.fetch_sub(1, Ordering::SeqCst);
        result?;
        let known = {
            let mut known = lock(&self.vectors);
            known.extend(vectors);
            // The vectors are shared, so this copies little. Others can go on meanwhile.
            known.clone()
        };
        matcher::find(fresh, all, &known, &mut |parts| {
            let mut vectors = Vectors::new();
            self.urgent.fetch_add(1, Ordering::SeqCst);
            let result = lock(&self.engine).embed_all(parts.into_iter(), &mut vectors, |_, _| {});
            self.urgent.fetch_sub(1, Ordering::SeqCst);
            result.map(|()| vectors)
        })
    }

    fn stop(&self, request: &Request, repo: &Mutex<Repo>) -> Response {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let mut repo = lock(repo);
            let Some(session) = repo.sessions.get_mut(&request.session) else {
                return Response::default();
            };
            if session.running == 0 || Instant::now() > deadline {
                return session.take();
            }
            drop(repo);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Loads the vectors of a repo and computes the missing ones, in the background.
    fn fill(self: &Arc<Self>, repo: Arc<Mutex<Repo>>) {
        let server = self.clone();
        std::thread::spawn(move || {
            let funcs: Vec<_> = {
                let repo = lock(&repo);
                repo.tree
                    .funcs()
                    .filter(|f| matcher::eligible(f))
                    .cloned()
                    .collect()
            };
            let mut todo = engine::missing(funcs.into_iter(), &lock(&server.vectors));
            let Ok(found) = lock(&server.engine).stored(todo.iter()) else {
                return;
            };
            todo.retain(|f| !found.contains_key(&f.key));
            lock(&server.vectors).extend(found);
            let _ = lock(&server.engine).load_model();
            // Too many to do while someone works. That is what `wehavethat index` is for.
            if todo.len() > MAX_FILL {
                return;
            }
            let mut done = 0;
            while done < todo.len() {
                while server.urgent.load(Ordering::SeqCst) > 0 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let mut vectors = Vectors::new();
                let Ok(n) = lock(&server.engine).embed_some(&todo[done..], &mut vectors) else {
                    return;
                };
                done += n;
                lock(&server.vectors).extend(vectors);
            }
        });
    }
}

impl Repo {
    fn session(&mut self, request: &Request) -> &mut Session {
        let session = self
            .sessions
            .entry(request.session.clone())
            .or_insert_with(|| Session {
                seen: Instant::now(),
                shown: HashSet::new(),
                waiting: vec![],
                running: 0,
                agents: HashMap::new(),
            });
        session.seen = Instant::now();
        session
            .agents
            .retain(|_, seen| seen.elapsed() < AGENT_QUIET);
        session.agents.insert(request.agent.clone(), Instant::now());
        session
    }

    /// Whether another session works in this folder too.
    fn shared(&self, request: &Request) -> bool {
        let mut sessions = self.sessions.iter();
        sessions.any(|(id, s)| *id != request.session && s.seen.elapsed() < SESSION_QUIET)
    }

    fn refresh(&mut self, root: &Path) {
        for Change { path, old, .. } in self.tree.refresh(root) {
            self.unclaimed.entry(path).or_insert(old);
        }
    }

    fn start(&mut self, request: &Request) {
        self.refresh(&request.root);
        if !self.shared(request) {
            self.unclaimed.clear();
        }
        self.session(request);
    }

    /// The changes that this session made. When it can't be told who made a change,
    /// nobody is asked about it.
    fn claim(&mut self, request: &Request) -> Vec<Change> {
        self.refresh(&request.root);
        let alone = self.session(request).agents.len() == 1;
        let shared = self.shared(request);
        let from_git = request.commands.iter().any(|c| switches_code(c));
        let edited: HashSet<&Path> = request
            .edited
            .iter()
            .filter_map(|p| p.strip_prefix(&request.root).ok())
            .collect();
        let mut claimed = vec![];
        let mut left = BTreeMap::new();
        for (path, old) in std::mem::take(&mut self.unclaimed) {
            let mine = if edited.contains(Path::new(&path)) {
                true
            } else if from_git {
                continue;
            } else if shared {
                request
                    .commands
                    .iter()
                    .any(|c| writes(c, &path, &request.root))
            } else if request.may_edit {
                true
            } else if alone {
                // Someone else, most likely the user in an editor.
                continue;
            } else {
                // Or one of the other subagents, which will tell us soon.
                false
            };
            if mine {
                let new = self.tree.files.get(&path).cloned();
                claimed.push(Change { path, old, new });
            } else {
                left.insert(path, old);
            }
        }
        self.unclaimed = left;
        claimed
    }
}

/// Whether a command names a file and looks like it writes to it, not only reads it.
fn writes(command: &str, path: &str, root: &Path) -> bool {
    const WRITERS: [&str; 12] = [
        "sed", "perl", "tee", "mv", "cp", "patch", "python", "python3", "node", "ruby", "awk", "dd",
    ];
    let edge = |c: char| !(c.is_alphanumeric() || matches!(c, '/' | '.' | '-' | '_'));
    let full = root.join(path);
    let named = command.split(edge).any(|w| {
        let w = w.strip_prefix("./").unwrap_or(w);
        w == path || Path::new(w) == full
    });
    named && (command.contains('>') || command.split(edge).any(|w| WRITERS.contains(&w)))
}

/// Whether a command makes git replace files with other versions of them. That code was
/// written before.
fn switches_code(command: &str) -> bool {
    let trim = |w: &str| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
    let mut words = command.split_whitespace().peekable();
    while let Some(word) = words.next() {
        let program = trim(word.rsplit('/').next().unwrap_or(word));
        if program != "git" && program != "gh" {
            continue;
        }
        // `git -C folder -c name=value checkout`, `gh pr checkout`
        while let Some(option) = words.next_if(|w| w.starts_with('-') || trim(w) == "pr") {
            if !matches!(option, "-C" | "-c") {
                continue;
            }
            // The value can be in quotes, with spaces.
            let value = words.next().unwrap_or("");
            let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
            if let Some(quote) = quote.filter(|q| value.len() < 2 || !value.ends_with(*q)) {
                let _ = words.by_ref().find(|w| w.ends_with(quote));
            }
        }
        let action = words.next().map(trim).unwrap_or_default();
        // These make a branch and leave the files alone.
        let creates = words
            .peek()
            .is_some_and(|w| matches!(*w, "-b" | "-B" | "-c" | "-C"));
        let switches = [
            "checkout",
            "switch",
            "pull",
            "merge",
            "rebase",
            "reset",
            "stash",
            "restore",
            "cherry-pick",
            "revert",
            "am",
        ];
        if switches.contains(&action.as_str()) && !creates {
            return true;
        }
    }
    false
}

/// Changes whenever the program is built again.
pub fn build_id() -> String {
    let built = std::env::current_exe()
        .and_then(std::fs::metadata)
        .and_then(|m| m.modified());
    format!("{} {:?}", env!("CARGO_PKG_VERSION"), built.ok())
}

pub fn socket_path() -> Result<PathBuf> {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir).join("wehavethat.sock")),
        None => Ok(engine::data_dir()?.join("server.sock")),
    }
}

/// Asks the server. `None` when it isn't there or takes too long.
pub fn ask(request: &Request, patience: Duration) -> Option<Response> {
    let stream = UnixStream::connect(socket_path().ok()?).ok()?;
    stream.set_read_timeout(Some(patience)).ok()?;
    stream.set_write_timeout(Some(patience)).ok()?;
    let mut line = serde_json::to_vec(request).ok()?;
    line.push(b'\n');
    (&stream).write_all(&line).ok()?;
    let mut answer = String::new();
    BufReader::new(&stream).read_line(&mut answer).ok()?;
    serde_json::from_str(&answer).ok()
}

/// Starts the server on its own, so that it outlives the hook. Says whether it listens.
pub fn start() -> Result<bool> {
    use std::os::unix::process::CommandExt;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("serve")
        .current_dir("/")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let socket = socket_path()?;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        // It also ends when another hook was quicker to start one.
        let ended = child.try_wait()?.is_some();
        if UnixStream::connect(&socket).is_ok() {
            return Ok(true);
        }
        if ended {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf, Repo);

    impl Folder {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("wehavethat-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let repo = Repo {
                tree: Tree::default(),
                sessions: HashMap::new(),
                unclaimed: BTreeMap::new(),
            };
            let mut folder = Self(dir, repo);
            folder.write("old.py", 0);
            folder
        }

        /// Writes a function that no other number gives.
        fn write(&mut self, file: &str, n: usize) {
            let src = format!("def f(x):\n    return g(x) + {}\n", "9".repeat(n + 1));
            std::fs::write(self.0.join(file), src).unwrap();
        }

        fn request(&self, session: &str) -> Request {
            Request {
                build: String::new(),
                event: Event::Batch,
                session: session.into(),
                agent: String::new(),
                root: self.0.clone(),
                edited: vec![],
                commands: vec![],
                may_edit: false,
            }
        }

        fn start(&mut self, session: &str) {
            let request = self.request(session);
            self.1.start(&request);
        }

        fn reads(&mut self, session: &str) -> Vec<String> {
            let request = self.request(session);
            self.claim(request)
        }

        fn edits(&mut self, session: &str, file: &str) -> Vec<String> {
            let mut request = self.request(session);
            request.edited.push(self.0.join(file));
            request.may_edit = true;
            self.claim(request)
        }

        fn runs(&mut self, session: &str, command: &str) -> Vec<String> {
            let mut request = self.request(session);
            request.commands.push(command.into());
            request.may_edit = true;
            self.claim(request)
        }

        fn claim(&mut self, request: Request) -> Vec<String> {
            self.1.claim(&request).into_iter().map(|c| c.path).collect()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_session_alone_gets_every_change_its_tools_made() {
        let mut f = Folder::new("alone");
        f.start("a");
        assert!(f.runs("a", "ls").is_empty());
        f.write("new.py", 1);
        assert_eq!(f.runs("a", "python gen.py"), ["new.py"]);
        assert!(f.runs("a", "ls").is_empty());
        f.write("new.py", 2);
        assert_eq!(f.edits("a", "new.py"), ["new.py"]);
    }

    #[test]
    fn what_the_user_edits_by_hand_is_not_the_agents() {
        let mut f = Folder::new("user");
        f.start("a");
        f.write("mine.py", 1);
        assert!(f.reads("a").is_empty());
        assert!(f.runs("a", "ls").is_empty());
    }

    #[test]
    fn two_sessions_only_get_their_own() {
        let mut f = Folder::new("two");
        f.start("a");
        f.write("early.py", 1);
        f.start("b");
        f.write("b.py", 2);
        // It can't be told who made these, so nobody hears about them.
        assert!(f.runs("a", "make").is_empty());
        assert_eq!(f.edits("b", "b.py"), ["b.py"]);
        assert!(f.runs("a", "cat early.py").is_empty());
        assert!(f.runs("a", "sed -i s/x/y/ very_early.py").is_empty());
        assert_eq!(f.runs("a", "sed -i s/x/y/ early.py"), ["early.py"]);
        assert!(f.edits("b", "early.py").is_empty());
        // Once b is gone, what is left over isn't pinned on a.
        f.write("late.py", 3);
        assert!(f.runs("a", "make").is_empty());
        f.1.sessions.remove("b");
        f.1.unclaimed.clear();
        assert!(f.runs("a", "make").is_empty());
    }

    #[test]
    fn a_subagent_that_only_reads_leaves_changes_to_the_others() {
        let mut f = Folder::new("agents");
        f.start("a");
        let request = |f: &Folder, agent: &str| Request {
            agent: agent.into(),
            ..f.request("a")
        };
        let (one, mut two) = (request(&f, "one"), request(&f, "two"));
        f.claim(one);
        f.write("new.py", 1);
        assert!(f.claim(request(&f, "one")).is_empty());
        two.may_edit = true;
        assert_eq!(f.claim(two), ["new.py"]);
    }

    #[test]
    fn long_messages_are_handed_over_in_parts() {
        let mut f = Folder::new("long");
        let request = f.request("a");
        let session = f.1.session(&request);
        session.waiting = vec!["a".repeat(6_000), "b".repeat(6_000), "c".into()];
        assert_eq!(session.take().message.unwrap().len(), 6_000);
        assert_eq!(session.take().message.unwrap().len(), 6_003);
        assert!(session.take().message.is_none());
    }

    #[test]
    fn code_from_git_is_not_new() {
        let mut f = Folder::new("git");
        f.start("a");
        f.write("pulled.py", 1);
        assert!(f.runs("a", "cd x && git pull --rebase").is_empty());
        assert!(f.runs("a", "ls").is_empty());
        f.write("made.py", 2);
        assert_eq!(
            f.runs("a", "cat > made.py; git add -A; git commit -m x"),
            ["made.py"]
        );
    }

    #[test]
    fn git_commands() {
        assert!(switches_code("git -C /x checkout main"));
        assert!(switches_code("npm i && git stash pop"));
        assert!(switches_code("(git -c a.b=c pull)"));
        assert!(switches_code("gh pr checkout 5"));
        assert!(!switches_code("git commit -m 'merge the two lists'"));
        assert!(!switches_code("git status; ./reset.sh"));
        assert!(switches_code("git -C \"/my repo\" pull"));
        assert!(!switches_code("git checkout -b feat"));
        assert!(!switches_code("git switch -c feat && ls"));
        assert!(!switches_code("npm run merge"));
        assert!(!switches_code("git apply fix.patch"));
    }
}
