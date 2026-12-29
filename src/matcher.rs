//! Decides which existing function, if any, a new one repeats.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::engine::Vectors;
use crate::parse::Func;
use crate::repo::Fresh;

/// Smaller functions look alike without doing the same job.
const MIN_TOKENS: usize = 20;
/// How much of what two functions use they have to share at least.
const MIN_SHARED: f32 = 0.4;
/// How much sharing everything adds to the closeness of the vectors, which is at most 1.
const SHARED_WEIGHT: f32 = 0.2;
/// What the two have to reach together. Together with the numbers above, this comes from
/// pairs in wLib's history that were judged by hand.
const MIN_SUM: f32 = 1.0;

pub struct Match {
    /// The new function, or in a scan the first of the two.
    pub func: Arc<Func>,
    pub like: Arc<Func>,
    /// 1 for an exact copy.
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

/// How rare each name, word and number is in the repo. Two functions that both use
/// `json` say little about each other; two that both use "KB" say a lot.
struct Rarity {
    seen: HashMap<u64, u32>,
    funcs: usize,
}

impl Rarity {
    fn new<'a>(all: impl ExactSizeIterator<Item = &'a Arc<Func>>) -> Self {
        let funcs = all.len();
        let mut seen = HashMap::new();
        for one in all.flat_map(|f| &f.uses) {
            *seen.entry(*one).or_default() += 1;
        }
        Self { seen, funcs }
    }

    fn weight(&self, what: u64) -> f32 {
        let seen = self.seen.get(&what).copied().unwrap_or(0);
        ((self.funcs as f32 + 2.0) / (seen as f32 + 1.0)).ln()
    }

    /// The share of what the two use that they have in common, from 0 to 1.
    fn shared(&self, a: &Func, b: &Func) -> f32 {
        let common = a.uses.iter().filter(|u| b.uses.binary_search(u).is_ok());
        let common: f32 = common.map(|u| self.weight(*u)).sum();
        let both: f32 = a.uses.iter().chain(&b.uses).map(|u| self.weight(*u)).sum();
        if both > 0.0 {
            common / (both - common)
        } else {
            0.0
        }
    }
}

/// How sure we are that one could replace the other, or `None` if we aren't.
fn compare(a: &Func, b: &Func, vectors: &Vectors, rarity: &Rarity) -> Option<f32> {
    judge(
        a,
        b,
        dot(vectors.get(&a.key)?, vectors.get(&b.key)?),
        rarity,
    )
}

/// The same for functions whose vectors are compared already.
fn judge(a: &Func, b: &Func, close: f32, rarity: &Rarity) -> Option<f32> {
    if close < MIN_SUM - SHARED_WEIGHT || a.group != b.group || a.path == b.path {
        return None;
    }
    // Every type has to write the methods of a trait itself.
    if !a.implements.is_empty() && a.implements == b.implements && a.name == b.name {
        return None;
    }
    if a.body == b.body {
        return Some(1.0);
    }
    if a.changes != b.changes {
        return None;
    }
    let shared = rarity.shared(a, b);
    let sum = close + SHARED_WEIGHT * shared;
    (shared >= MIN_SHARED && sum >= MIN_SUM).then_some(sum / (1.0 + SHARED_WEIGHT))
}

/// The closest function for each new one.
pub fn find(fresh: &[Fresh], all: &[Arc<Func>], vectors: &Vectors) -> Vec<Match> {
    let rarity = Rarity::new(all.iter());
    let mut out: Vec<Match> = vec![];
    for Fresh { func, before } in fresh {
        let best = all
            .iter()
            .filter_map(|other| {
                let score = compare(func, other, vectors, &rarity)?;
                // It was like that before this change, so it's no news.
                let known = before
                    .as_ref()
                    .is_some_and(|b| compare(b, other, vectors, &rarity).is_some());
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
    for (x, y) in a.as_chunks::<16>().0.iter().zip(b.as_chunks::<16>().0) {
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
    let rarity = Rarity::new(all.iter());
    let all: Vec<_> = all
        .iter()
        .filter_map(|f| Some((f, vectors.get(&f.key)?)))
        .collect();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut pairs: Vec<(usize, usize, f32)> = std::thread::scope(|scope| {
        let (all, rarity) = (&all, &rarity);
        let workers: Vec<_> = (0..threads)
            .map(|t| {
                scope.spawn(move || {
                    let mut pairs = vec![];
                    for i in (t..all.len()).step_by(threads) {
                        let (a, va) = all[i];
                        for (j, (b, vb)) in all.iter().enumerate().skip(i + 1) {
                            if let Some(score) = judge(a, b, dot(va, vb), rarity) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse;

    #[test]
    fn methods_of_the_same_trait_are_not_copies() {
        let func = |path: &str, header: &str, name: &str| {
            let src = format!("{header} {{ fn {name}(&self) -> u8 {{ save(self.a, 7) }} }}");
            parse(path, &src).pop().unwrap()
        };
        let like = |a: &Func, b: &Func| {
            let rarity = Rarity {
                seen: HashMap::new(),
                funcs: 2,
            };
            judge(a, b, 1.0, &rarity).is_some()
        };
        let one = func("a.rs", "impl Module for A", "settings");
        assert!(!like(
            &one,
            &func("b.rs", "impl core::Module for B", "settings")
        ));
        assert!(like(&one, &func("b.rs", "impl Module for B", "other")));
        assert!(like(&one, &func("b.rs", "impl Other for B", "settings")));
        assert!(like(&one, &func("b.rs", "impl B", "settings")));
    }
}
