//! Decides which existing function, if any, a new one repeats.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::engine::Vectors;
use crate::parse::Func;
use crate::repo::Fresh;

/// Smaller functions look alike without doing the same job.
const MIN_TOKENS: usize = 20;
const MIN_SCORE: f32 = 0.90;

pub struct Match {
    /// The new function, or in a scan the first of the two.
    pub func: Arc<Func>,
    pub like: Arc<Func>,
    pub score: f32,
}

impl Match {
    /// Names the pair, whichever of the two is the new one.
    pub fn pair(&self) -> (String, String) {
        let id = |f: &Func| format!("{}:{}.{}", f.path, f.owner, f.name);
        let (a, b) = (id(&self.func), id(&self.like));
        if a < b { (a, b) } else { (b, a) }
    }
}

/// Whether a function is worth indexing at all.
pub fn eligible(func: &Func) -> bool {
    !func.stub && !func.intended && !func.test && func.tokens >= MIN_TOKENS
}

/// How sure we are that one could replace the other, or `None` if we aren't.
fn compare(a: &Func, b: &Func, vectors: &Vectors) -> Option<f32> {
    judge(a, b, dot(vectors.get(&a.key)?, vectors.get(&b.key)?))
}

/// The same for functions whose vectors are compared already.
fn judge(a: &Func, b: &Func, score: f32) -> Option<f32> {
    if score < MIN_SCORE || a.group != b.group || a.path == b.path {
        return None;
    }
    Some(if a.body == b.body { 1.0 } else { score })
}

/// The closest function for each new one.
pub fn find(fresh: &[Fresh], all: &[Arc<Func>], vectors: &Vectors) -> Vec<Match> {
    let mut out: Vec<Match> = vec![];
    for Fresh { func, before } in fresh {
        let best = all
            .iter()
            .filter_map(|other| {
                let score = compare(func, other, vectors)?;
                // It was like that before this change, so it's no news.
                let known = before
                    .as_ref()
                    .is_some_and(|b| compare(b, other, vectors).is_some());
                (!known).then_some((score, other))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((score, like)) = best {
            let new = Match {
                func: func.clone(),
                like: like.clone(),
                score,
            };
            // Two new functions can be each other's closest.
            if out.iter().all(|m| m.pair() != new.pair()) {
                out.push(new);
            }
        }
    }
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    out
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    // In chunks, so that the compiler can use the wide registers.
    let mut sums = [0.0; 16];
    for (x, y) in a.chunks_exact(16).zip(b.chunks_exact(16)) {
        for i in 0..16 {
            sums[i] += x[i] * y[i];
        }
    }
    sums.iter().sum()
}

/// Functions in the repo that repeat each other.
pub struct Group {
    pub funcs: Vec<Arc<Func>>,
    pub score: f32,
}

/// Compares every function with every other one. The surest groups come first.
pub fn scan(all: &[Arc<Func>], vectors: &Vectors) -> Vec<Group> {
    let all: Vec<_> = all
        .iter()
        .filter_map(|f| Some((f, vectors.get(&f.key)?)))
        .collect();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut pairs: Vec<(usize, usize, f32)> = std::thread::scope(|scope| {
        let all = &all;
        let workers: Vec<_> = (0..threads)
            .map(|t| {
                scope.spawn(move || {
                    let mut pairs = vec![];
                    for i in (t..all.len()).step_by(threads) {
                        let (a, va) = all[i];
                        for (j, (b, vb)) in all.iter().enumerate().skip(i + 1) {
                            if let Some(score) = judge(a, b, dot(va, vb)) {
                                pairs.push((i, j, score));
                            }
                        }
                    }
                    pairs
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    });
    pairs.sort_by(|a, b| b.2.total_cmp(&a.2).then((a.0, a.1).cmp(&(b.0, b.1))));
    let close: HashSet<(usize, usize)> = pairs.iter().map(|p| (p.0, p.1)).collect();

    let mut groups: Vec<(Vec<usize>, f32)> = vec![];
    let mut group_of: HashMap<usize, usize> = HashMap::new();
    for (i, j, score) in pairs {
        let (group, new) = match (group_of.get(&i), group_of.get(&j)) {
            (None, None) => {
                group_of.extend([(i, groups.len()), (j, groups.len())]);
                groups.push((vec![i, j], score));
                continue;
            }
            (Some(&group), None) => (group, j),
            (None, Some(&group)) => (group, i),
            _ => continue,
        };
        // Close to one member isn't enough, or a chain of small steps joins everything.
        let members = &mut groups[group].0;
        let fits = members
            .iter()
            .filter(|m| close.contains(&(new.min(**m), new.max(**m))));
        if fits.count() * 2 > members.len() {
            members.push(new);
            group_of.insert(new, group);
        }
    }
    let to_group = |(members, score): (Vec<usize>, f32)| Group {
        funcs: members.into_iter().map(|i| all[i].0.clone()).collect(),
        score,
    };
    groups.into_iter().map(to_group).collect()
}
