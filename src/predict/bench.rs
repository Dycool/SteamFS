//! Deterministic shadow comparison. Predictions do not change the trace.
//! Each request is 4 KiB in one 64 KiB chunk, 30 ms apart.
use super::*;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default)]
struct Associations {
    recent: VecDeque<usize>,
    visits: HashMap<usize, usize>,
    edges: HashMap<usize, BTreeMap<usize, usize>>,
}
impl Associations {
    fn observe(&mut self, chunk: usize, repeated: bool) -> Vec<usize> {
        if self.recent.back() == Some(&chunk) {
            return vec![];
        }
        *self.visits.entry(chunk).or_default() += 1;
        for &prev in &self.recent {
            if prev != chunk {
                *self
                    .edges
                    .entry(prev)
                    .or_default()
                    .entry(chunk)
                    .or_default() += 1;
            }
        }
        if self.recent.len() == 4 {
            self.recent.pop_front();
        }
        self.recent.push_back(chunk);
        let mut neighbors = self
            .edges
            .get(&chunk)
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        neighbors.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
        let visits = self.visits[&chunk] - 1;
        neighbors
            .into_iter()
            .take(4)
            .filter_map(|(&next, &count)| {
                let keep = if repeated {
                    count >= 2 && count + 1 >= visits.max(self.visits[&next])
                } else {
                    2 * count >= visits
                };
                keep.then_some(next)
            })
            .collect()
    }
}
#[derive(Default, Debug)]
struct Score {
    early: usize,
    matched: usize,
    issued: usize,
}
fn run(name: &str, trace: &[usize], capacity: usize) -> Score {
    let mut pattern = Pattern::default();
    let mut history = Associations::default();
    let mut pending = HashMap::new();
    let mut resident = HashSet::new();
    let mut score = Score::default();
    for (tick, &chunk) in trace.iter().enumerate() {
        if tick >= capacity {
            resident.remove(&trace[tick - capacity]);
        }
        resident.insert(chunk);
        let hit = pending.remove(&chunk);
        if let Some(predicted) = hit {
            score.matched += 1;
            score.early += usize::from(tick - predicted >= 2);
        }
        let guesses = match name {
            "PG" | "Mithril" => history.observe(chunk, name == "Mithril"),
            _ => match pattern.observe(
                Mode::parse(name).unwrap(),
                chunk as u64 * 65536,
                4096,
                chunk,
                chunk,
                hit.is_some(),
            ) {
                Ahead::Next(n) => (chunk + 1..=chunk + n).collect(),
                Ahead::Stride(d, n) => (1..=n)
                    .filter_map(|i| chunk.checked_add_signed((d / 65536) as isize * i as isize))
                    .collect(),
            },
        };
        for guess in guesses {
            if guess < 1024 && !resident.contains(&guess) {
                pending.entry(guess).or_insert(tick);
            }
        }
    }
    score.issued = score.matched + pending.len();
    score
}
#[test]
fn compare_policies() {
    let mut random = (0..1024).collect::<Vec<_>>();
    let mut seed = 731u32;
    for n in (1..1024).rev() {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        random.swap(n, seed as usize % (n + 1));
    }
    let indices = 0..128;
    let traces = [
        ("sequential", indices.clone().collect::<Vec<_>>()),
        (
            "two",
            indices.clone().map(|i| i / 2 + i % 2 * 500).collect(),
        ),
        (
            "four",
            indices.clone().map(|i| i / 4 + i % 4 * 200).collect(),
        ),
        ("reordered", indices.clone().map(|i| i ^ 1).collect()),
        (
            "noisy",
            indices
                .clone()
                .map(|i| if i % 9 == 8 { 900 - i } else { 5 * i })
                .collect(),
        ),
        ("random", random[..128].to_vec()),
        ("repeat", indices.map(|i| (i % 32) * (i % 32)).collect()),
    ];
    for (label, trace) in traces {
        let cap = if label == "repeat" { 16 } else { 1024 };
        for name in [
            "Auto",
            "Demand",
            "NextChunk",
            "Adaptive",
            "MultiStream",
            "Scan",
            "Leap",
            "Tap",
            "Juice",
            "Fixed",
            "PG",
            "Mithril",
        ] {
            let s = run(name, &trace, cap);
            assert!(s.early <= s.matched && s.matched <= s.issued);
            if name == "Auto" {
                match label {
                    "sequential" | "two" | "four" | "reordered" => assert!(s.early >= 120),
                    "noisy" => assert!(s.early >= 90),
                    "random" => assert!(s.issued <= 8),
                    _ => {}
                }
            }
            if name == "Demand" {
                assert_eq!(s.issued, 0)
            }
            if name == "PG" || name == "Mithril" {
                assert_eq!(s.early > 0, label == "repeat")
            }
            if label == "sequential" && name == "NextChunk" {
                assert_eq!((s.matched, s.early), (127, 0))
            }
            if label == "four" && name == "MultiStream" {
                assert!(s.early > 100)
            }
            if label == "noisy" && name == "Leap" {
                assert!(s.early > 70)
            }
            println!("{label} {name} {}/{}/{}", s.early, s.matched, s.issued);
        }
    }
}
