//! Decides which existing function, if any, a new one repeats.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;

use crate::engine::Vectors;
use crate::parse::{self, Func};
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
/// Vectors this close need to share less, because a copy can write the same thing with other
/// texts and helpers.
const VERY_CLOSE: f32 = 0.94;
const MIN_SHARED_VERY_CLOSE: f32 = 0.25;

/// A part of a new function can repeat a whole other one. The part has no name and no
/// parameters, which costs it some closeness, so it has to reach a bit less.
const MIN_SUM_PART: f32 = 0.95;
/// But it has to cover most of the other function, and neither of them can be tiny.
const MIN_COVERED: f32 = 0.75;
const MIN_COMMON: f32 = 17.0;
const MIN_TOKENS_PART: usize = 35;
const MIN_TOKENS_COVERED: usize = 40;
/// A part was in the function before the change if that shared this much with the other one.
const KNOWN_PART: f32 = 0.3;
/// How many parts of one function get a vector, and how many are reported.
const PARTS_TRIED: usize = 4;
const PARTS_SHOWN: usize = 2;

pub struct Match {
    /// The new function, or in a scan the first of the two.
    pub func: Arc<Func>,
    pub like: Arc<Func>,
    /// The part of `func` that is like the other one, if it isn't all of it.
    pub part: Option<Arc<Func>>,
    /// 1 for an exact copy.
    pub score: f32,
}

impl Match {
    /// The new code that is like the other function.
    fn lines(&self) -> &Func {
        self.part.as_ref().unwrap_or(&self.func)
    }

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

    /// The weight of all that a function uses.
    fn total(&self, func: &Func) -> f32 {
        func.uses.iter().map(|u| self.weight(*u)).sum()
    }

    /// The weight of what the two have in common.
    fn common(&self, a: &Func, b: &Func) -> f32 {
        let common = a.uses.iter().filter(|u| b.uses.binary_search(u).is_ok());
        common.map(|u| self.weight(*u)).sum()
    }

    /// The share of what the two use that they have in common, from 0 to 1.
    fn shared(&self, a: &Func, b: &Func) -> f32 {
        let common = self.common(a, b);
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
    if close < MIN_SUM - SHARED_WEIGHT || !comparable(a, b) {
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
    let alike = shared >= MIN_SHARED && sum >= MIN_SUM
        || shared >= MIN_SHARED_VERY_CLOSE && close >= VERY_CLOSE;
    alike.then_some(sum / (1.0 + SHARED_WEIGHT))
}

fn comparable(a: &Func, b: &Func) -> bool {
    // Every type has to write the methods of a trait itself.
    let same_method = a.name == b.name && a.implements == b.implements;
    a.group == b.group && a.path != b.path && !(same_method && !a.implements.is_empty())
}

/// The closest function for each new one. If there is none, the closest ones for parts of
/// it. `embed` gives those parts their vectors.
pub fn find(
    fresh: &[Fresh],
    all: &[Arc<Func>],
    vectors: &Vectors,
    embed: &mut dyn FnMut(Vec<Arc<Func>>) -> Result<Vectors>,
) -> Result<Vec<Match>> {
    let rarity = Rarity::new(all.iter());
    let mut out: Vec<Match> = vec![];
    let mut rest = vec![];
    for one in fresh {
        let Fresh { func, before } = one;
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
                part: None,
                score,
            };
            // Two new functions can be each other's closest.
            if out.iter().all(|m| m.pair() != new.pair()) {
                out.push(new);
            }
        } else {
            rest.push(one);
        }
    }
    // What a part could repeat, with the weight of what it uses.
    let whole: Vec<(&Arc<Func>, f32)> = all
        .iter()
        .filter(|f| f.tokens >= MIN_TOKENS_COVERED)
        .map(|f| (f, rarity.total(f)))
        .filter(|(_, total)| *total >= MIN_COMMON)
        .collect();
    for one in rest {
        for new in find_parts(one, &whole, vectors, &rarity, embed)? {
            // A function inside of this one can be the match already.
            let same_lines = |m: &Match| overlap(m.lines(), new.lines());
            if out
                .iter()
                .any(|m| m.like.key == new.like.key && same_lines(m))
            {
                continue;
            }
            // Or it is like a function inside of the other one. Then the bigger pair says it all.
            out.retain(|m| !(inside(m.lines(), new.lines()) && inside(&m.like, &new.like)));
            out.push(new);
        }
    }
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    Ok(out)
}

fn overlap(a: &Func, b: &Func) -> bool {
    a.path == b.path && a.line <= b.end && b.line <= a.end
}

fn inside(a: &Func, b: &Func) -> bool {
    a.path == b.path && b.line <= a.line && a.end <= b.end
}

/// Functions that a part of a new one repeats.
fn find_parts(
    Fresh { func, before }: &Fresh,
    whole: &[(&Arc<Func>, f32)],
    vectors: &Vectors,
    rarity: &Rarity,
    embed: &mut dyn FnMut(Vec<Arc<Func>>) -> Result<Vectors>,
) -> Result<Vec<Match>> {
    if func.tokens <= MIN_TOKENS_PART {
        return Ok(vec![]);
    }
    let covers = |a: &Func, b: &Func, total: f32| {
        let common = rarity.common(a, b);
        common >= MIN_COMMON && common >= MIN_COVERED * total
    };
    let mut others: Vec<(&Arc<Func>, f32)> = whole
        .iter()
        .copied()
        .filter(|(b, _)| comparable(func, b))
        .filter(|(b, total)| covers(func, b, *total))
        // It calls the other one already.
        .filter(|(b, _)| func.uses.binary_search(&parse::name_use(&b.name)).is_err())
        .collect();
    if others.is_empty() {
        return Ok(vec![]);
    }
    if let Some(before) = before {
        let had = parse::pieces(before, MIN_TOKENS_PART / 2);
        others.retain(|(b, _)| {
            let known = |a: &Func| rarity.shared(a, b) >= KNOWN_PART;
            !known(before) && !had.iter().any(known)
        });
    }
    let mut tries: Vec<(f32, Arc<Func>, &Arc<Func>)> = vec![];
    for part in parse::pieces(func, MIN_TOKENS_PART) {
        let part = Arc::new(part);
        for (other, total) in &others {
            let shared = rarity.shared(&part, other);
            if shared >= MIN_SHARED && part.changes == other.changes && covers(&part, other, *total)
            {
                tries.push((shared, part.clone(), *other));
            }
        }
    }
    tries.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut seen = HashSet::new();
    let mut parts = vec![];
    for (_, part, _) in &tries {
        if seen.len() < PARTS_TRIED && seen.insert(part.key) {
            parts.push(part.clone());
        }
    }
    if parts.is_empty() {
        return Ok(vec![]);
    }
    let part_vectors = embed(parts)?;
    let mut found: Vec<Match> = tries
        .into_iter()
        .filter_map(|(shared, part, other)| {
            let close = dot(part_vectors.get(&part.key)?, vectors.get(&other.key)?);
            let sum = close + SHARED_WEIGHT * shared;
            (sum >= MIN_SUM_PART).then(|| Match {
                func: func.clone(),
                like: other.clone(),
                part: Some(part),
                score: sum / (1.0 + SHARED_WEIGHT),
            })
        })
        .collect();
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut out: Vec<Match> = vec![];
    for new in found {
        let part = new.part.as_ref().unwrap();
        let taken = |m: &Match| overlap(m.part.as_ref().unwrap(), part);
        if out.len() < PARTS_SHOWN && !out.iter().any(taken) {
            out.push(new);
        }
    }
    Ok(out)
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

    #[test]
    fn a_part_can_repeat_a_whole_function() {
        let file_hash = "def file_hash(name):\n    d = hashlib.sha256()\n    with open(name, 'rb') as f:\n        while chunk := f.read(65536):\n            d.update(chunk)\n    return d.hexdigest()\n";
        let receipt = "def receipt(path, out):\n    h = hashlib.sha256()\n    with open(path, 'rb') as file:\n        while block := file.read(65536):\n            h.update(block)\n    total = h.hexdigest()\n    send(out, total, label='receipt', retries=5)\n    announce(out, title='sent')\n";
        let get = |path: &str, src: &str| Arc::new(parse(path, src).pop().unwrap());
        let (old, new) = (get("a.py", file_hash), get("b.py", receipt));
        // Enough other functions to make their names rare.
        let others = (0..200).map(|i| {
            get(
                &format!("o{i}.py"),
                &format!("def f(a):\n    return a.x{i}(y{i}, z{i})\n"),
            )
        });
        let all: Vec<_> = others.chain([old.clone(), new.clone()]).collect();
        let vector = |first: f32| -> crate::store::Vector {
            let mut v = vec![0.0; 256];
            v[0] = first;
            v[1] = (1.0 - first * first).sqrt();
            v.into()
        };
        let vectors = Vectors::from([(old.key, vector(1.0)), (new.key, vector(0.6))]);
        let run = |before: Option<Arc<Func>>| {
            let fresh = [Fresh {
                func: new.clone(),
                before,
            }];
            let mut embed = |parts: Vec<Arc<Func>>| {
                assert!(parts.len() <= PARTS_TRIED);
                Ok(parts.iter().map(|p| (p.key, vector(0.9))).collect())
            };
            find(&fresh, &all, &vectors, &mut embed).unwrap()
        };
        let found = run(None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].like.name, "file_hash");
        let part = found[0].part.as_ref().unwrap();
        assert!(part.line >= 2 && part.end <= 6);
        // Only something else in it changed.
        let before = get("b.py", &receipt.replace("retries=5", "retries=6"));
        assert!(run(Some(before)).is_empty());
    }
}
