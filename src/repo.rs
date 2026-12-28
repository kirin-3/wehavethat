//! The functions of a repo as they are on disk, or as they were in a commit.

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result, bail, ensure};
use ignore::WalkBuilder;
use ignore::gitignore::Gitignore;

use crate::parse::{self, Func, Hash};

/// Paths in this file, written like in a .gitignore, are left out.
const IGNORE_FILE: &str = ".wehavethatignore";

/// Size and time of change. If they are the same, the file is taken to be the same.
type Stamp = (u64, Option<SystemTime>);

pub struct File {
    stamp: Stamp,
    pub funcs: Vec<Arc<Func>>,
}

/// A file before and after a change. `None` means that it wasn't there.
pub struct Change {
    pub path: String,
    pub old: Option<Arc<File>>,
    pub new: Option<Arc<File>>,
}

/// A function that a change added or rewrote.
pub struct Fresh {
    pub func: Arc<Func>,
    /// What it was before, if it was rewritten.
    pub before: Option<Arc<Func>>,
}

#[derive(Default, Clone)]
pub struct Tree {
    pub files: BTreeMap<String, Arc<File>>,
}

impl Tree {
    pub fn funcs(&self) -> impl Iterator<Item = &Arc<Func>> {
        self.files.values().flat_map(|f| &f.funcs)
    }

    /// Reads what changed on disk since the last call.
    pub fn refresh(&mut self, root: &Path) -> Vec<Change> {
        let on_disk = list(root);
        let mut changes = vec![];
        let gone: Vec<_> = self
            .files
            .keys()
            .filter(|p| !on_disk.contains_key(*p))
            .cloned()
            .collect();
        for path in gone {
            let old = self.files.remove(&path);
            changes.push(Change {
                path,
                old,
                new: None,
            });
        }
        let stale: Vec<_> = on_disk
            .into_iter()
            .filter(|(path, stamp)| self.files.get(path).is_none_or(|f| f.stamp != *stamp))
            .collect();
        for (path, file) in parallel(stale, |(path, stamp)| {
            let src = std::fs::read(root.join(&path)).unwrap_or_default();
            let file = read_file(&path, &src, stamp);
            (path, file)
        }) {
            let new = Arc::new(file);
            let old = self.files.insert(path.clone(), new.clone());
            changes.push(Change {
                path,
                old,
                new: Some(new),
            });
        }
        changes
    }

    /// The whole repo as it was in a commit.
    pub fn at_commit(root: &Path, commit: &str) -> Result<Self> {
        let out = git(
            root,
            &["ls-tree", "-r", "-z", "--name-only", "--full-tree", commit],
        )?;
        let left_out = left_out(root);
        let paths: Vec<_> = out
            .split('\0')
            .filter(|p| wanted(p) && !left_out(p))
            .map(String::from)
            .collect();
        let files = files_at(root, commit, paths)?;
        Ok(Self {
            files: files
                .into_iter()
                .filter_map(|(p, f)| Some((p, f?)))
                .collect(),
        })
    }
}

fn wanted(path: &str) -> bool {
    // Paths are handed to git one per line.
    parse::is_source(path) && !parse::is_test_path(path) && !path.contains('\n')
}

fn read_file(path: &str, src: &[u8], stamp: Stamp) -> File {
    let funcs = parse::parse(path, &String::from_utf8_lossy(src));
    File {
        stamp,
        funcs: funcs
            .into_iter()
            .filter(|f| !f.test)
            .map(Arc::new)
            .collect(),
    }
}

/// The source files git would see, tracked or not, with paths relative to the root.
fn list(root: &Path) -> BTreeMap<String, Stamp> {
    let top = root.to_path_buf();
    WalkBuilder::new(root)
        .hidden(false)
        .ignore(false)
        .add_custom_ignore_filename(IGNORE_FILE)
        // Another repo or a worktree inside this one isn't part of it.
        .filter_entry(move |e| {
            let folder = e.file_type().is_some_and(|t| t.is_dir());
            !folder || e.path() == top || e.file_name() != ".git" && !e.path().join(".git").exists()
        })
        .build()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            if !entry.file_type()?.is_file() {
                return None;
            }
            let path = entry.path().strip_prefix(root).ok()?.to_str()?;
            if !wanted(path) {
                return None;
            }
            let meta = entry.metadata().ok()?;
            Some((path.to_string(), (meta.len(), meta.modified().ok())))
        })
        .collect()
}

/// What `.wehavethatignore` leaves out, for files that don't come from the disk.
fn left_out(root: &Path) -> impl Fn(&str) -> bool {
    let rules = Gitignore::new(root.join(IGNORE_FILE)).0;
    move |path| rules.matched_path_or_any_parents(path, false).is_ignore()
}

/// Runs `work` on every item, on all cores.
fn parallel<T: Send, R: Send>(items: Vec<T>, work: impl Fn(T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    if items.len() < 8 || threads == 1 {
        return items.into_iter().map(work).collect();
    }
    let queue = std::sync::Mutex::new(items.into_iter());
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = vec![];
                    loop {
                        let item = queue.lock().unwrap().next();
                        let Some(item) = item else { return done };
                        done.push(work(item));
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    })
}

/// Picks out the functions that are new. A function that only moved or got another name
/// is not new, and neither is one where only comments or layout changed.
pub fn fresh(changes: &[Change]) -> Vec<Fresh> {
    fn bodies(file: &Option<Arc<File>>) -> HashSet<Hash> {
        file.iter().flat_map(|f| &f.funcs).map(|f| f.body).collect()
    }
    // What files lost. If a copy stays behind in the file, it isn't lost.
    let mut lost: Vec<&Arc<Func>> = vec![];
    for change in changes {
        let new = bodies(&change.new);
        let old = change.old.iter().flat_map(|f| &f.funcs);
        lost.extend(old.filter(|f| !new.contains(&f.body)));
    }
    let lost_bodies: HashSet<Hash> = lost.iter().map(|f| f.body).collect();
    let mut out = vec![];
    for change in changes {
        let old = bodies(&change.old);
        for func in change.new.iter().flat_map(|f| &f.funcs) {
            if old.contains(&func.body) || lost_bodies.contains(&func.body) {
                continue;
            }
            let same_name = || lost.iter().filter(|f| f.name == func.name);
            let before = same_name()
                .find(|f| f.path == func.path && f.owner == func.owner)
                .or_else(|| same_name().next())
                .map(|f| Arc::clone(f));
            out.push(Fresh {
                func: func.clone(),
                before,
            });
        }
    }
    out
}

/// What changed between two commits, or since a commit if `to` is `None`.
/// `tree` holds the newer side.
pub fn changes(root: &Path, from: &str, to: Option<&str>, tree: &Tree) -> Result<Vec<Change>> {
    let mut args = vec![
        "diff",
        "--name-only",
        "--no-renames",
        "--relative",
        "-z",
        from,
    ];
    args.extend(to);
    args.push("--");
    let mut paths: HashSet<String> = git(root, &args)?.split('\0').map(String::from).collect();
    if to.is_none() {
        let untracked = git(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
        paths.extend(untracked.split('\0').map(String::from));
    }
    let left_out = left_out(root);
    let mut paths: Vec<_> = paths
        .into_iter()
        .filter(|p| wanted(p) && !left_out(p))
        .collect();
    paths.sort();
    let old = files_at(root, from, paths)?;
    let changes = old.into_iter().map(|(path, old)| Change {
        new: tree.files.get(&path).cloned(),
        path,
        old,
    });
    // Neither side has files that the index leaves out.
    Ok(changes
        .filter(|c| c.old.is_some() || c.new.is_some())
        .collect())
}

/// Reads files as they were in a commit. A file that wasn't there comes back as `None`.
fn files_at(
    root: &Path,
    commit: &str,
    paths: Vec<String>,
) -> Result<Vec<(String, Option<Arc<File>>)>> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("could not run git")?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut sources = vec![];
    for path in paths {
        // One at a time, so that neither side waits on a full pipe.
        writeln!(stdin, "{commit}:./{path}")?;
        stdin.flush()?;
        let mut header = String::new();
        ensure!(
            stdout.read_line(&mut header)? > 0,
            "git stopped while reading {path}"
        );
        let src = match header
            .trim_end()
            .rsplit(' ')
            .next()
            .map(str::parse::<usize>)
        {
            Some(Ok(size)) => {
                let mut src = vec![0; size + 1];
                stdout.read_exact(&mut src)?;
                src.pop();
                Some(src)
            }
            _ => None,
        };
        sources.push((path, src));
    }
    drop(stdin);
    child.wait()?;
    Ok(parallel(sources, |(path, src)| {
        let file = src.map(|src| Arc::new(read_file(&path, &src, Default::default())));
        (path, file)
    }))
}

pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .context("could not run git")?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The commit to compare with for uncommitted changes. Before the first commit, that is
/// an empty folder.
pub fn head(root: &Path) -> Result<String> {
    git(root, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .or_else(|_| git(root, &["hash-object", "-t", "tree", "/dev/null"]))
        .map(|id| id.trim().to_string())
}

/// Where two branches split. What happened on the first one since then isn't the
/// second one's work.
pub fn split(root: &Path, a: &str, b: &str) -> String {
    let base = git(root, &["merge-base", a, b]).unwrap_or_default();
    if base.is_empty() {
        a.to_string()
    } else {
        base.trim().to_string()
    }
}

/// The top folder of the repo around `dir`, or `dir` itself outside of git.
pub fn root_of(dir: &Path) -> Result<PathBuf> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("could not find {}", dir.display()))?;
    let top = dir.ancestors().find(|d| d.join(".git").exists());
    Ok(top.unwrap_or(&dir).to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    const F: &str = "def f(x):\n    return g(x) + 1\n";

    fn change(path: &str, old: &str, new: &str) -> Change {
        let file = |src: &str| {
            (!src.is_empty()).then(|| Arc::new(read_file(path, src.as_bytes(), Default::default())))
        };
        Change {
            path: path.into(),
            old: file(old),
            new: file(new),
        }
    }

    fn names(changes: &[Change]) -> Vec<(String, bool)> {
        let fresh = fresh(changes).into_iter();
        fresh
            .map(|f| (f.func.name.clone(), f.before.is_some()))
            .collect()
    }

    #[test]
    fn new_and_rewritten() {
        let other = "def h(x):\n    return g(x) + 2\n";
        assert_eq!(names(&[change("a.py", "", F)]), [("f".into(), false)]);
        assert_eq!(
            names(&[change("a.py", F, &format!("{F}\n{other}"))]),
            [("h".into(), false)]
        );
        let edited = F.replace('1', "5");
        assert_eq!(names(&[change("a.py", F, &edited)]), [("f".into(), true)]);
    }

    #[test]
    fn moved_renamed_and_untouched() {
        assert!(names(&[change("a.py", F, "\n\n# Comment\n"), change("b.py", "", F)]).is_empty());
        assert!(names(&[change("a.py", F, &F.replace("f(", "better_name("))]).is_empty());
        assert!(names(&[change("a.py", F, &format!("import os\n\n{F}"))]).is_empty());
        assert!(names(&[change("a.py", F, "")]).is_empty());
    }

    #[test]
    fn a_copy_is_new() {
        let changes = [
            change("a.py", F, &format!("X = 1\n{F}")),
            change("b.py", "", F),
        ];
        assert_eq!(names(&changes), [("f".into(), false)]);
    }

    #[test]
    fn reads_the_disk_and_commits() {
        let dir = std::env::temp_dir().join(format!("wehavethat-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("skip")).unwrap();
        std::fs::create_dir_all(dir.join("nested/.git")).unwrap();
        std::fs::write(dir.join("nested/c.py"), F).unwrap();
        let run = |args: &[&str]| git(&dir, args).unwrap();
        run(&["init", "-q"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "user.email", "t@t"]);
        std::fs::write(dir.join("a.py"), F).unwrap();
        std::fs::write(dir.join("test_a.py"), F).unwrap();
        std::fs::write(dir.join("skip/b.py"), F).unwrap();
        std::fs::write(dir.join(IGNORE_FILE), "skip/\n").unwrap();
        run(&["add", "a.py", "test_a.py", "skip"]);
        run(&["commit", "-qm", "one"]);

        let mut tree = Tree::default();
        let first = tree.refresh(&dir);
        assert_eq!(
            first.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
            ["a.py"]
        );
        assert!(tree.refresh(&dir).is_empty());

        // An edit and a new file with a space and an accent in its name.
        std::fs::write(dir.join("a.py"), F.replace('1', "50")).unwrap();
        std::fs::write(dir.join("é b.py"), F.replace("f(", "k(")).unwrap();
        let mut changed: Vec<_> = tree.refresh(&dir).into_iter().map(|c| c.path).collect();
        changed.sort();
        assert_eq!(changed, ["a.py", "é b.py"]);
        let since = changes(&dir, "HEAD", None, &tree).unwrap();
        assert_eq!(since.len(), 2);
        assert!(since[0].old.is_some() && since[1].old.is_none());

        run(&["add", "a.py", "é b.py"]);
        run(&["commit", "-qm", "two"]);
        let now = Tree::at_commit(&dir, "HEAD").unwrap();
        let mut paths: Vec<_> = now.files.keys().collect();
        paths.sort();
        assert_eq!(paths, ["a.py", "é b.py"]);
        assert_eq!(
            changes(&dir, "HEAD~1", Some("HEAD"), &now).unwrap().len(),
            2
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
