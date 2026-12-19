use anyhow::{Result, bail};
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Auto,
    Demand,
    NextChunk,
    MultiStream,
    Scan,
    Adaptive,
    Leap,
    Tap,
    Juice,
    Fixed,
}
impl Mode {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "demand" => Self::Demand,
            "nextchunk" | "obl" => Self::NextChunk,
            "multistream" => Self::MultiStream,
            "scan" | "zfetch" => Self::Scan,
            "adaptive" => Self::Adaptive,
            "leap" => Self::Leap,
            "tap" => Self::Tap,
            "juice" => Self::Juice,
            "fixed" => Self::Fixed,
            _ => bail!("Unknown read mode"),
        })
    }
}

#[derive(Default)]
pub struct Pattern {
    streams: VecDeque<(usize, usize)>,
    steps: VecDeque<i64>,
    prev: Option<(usize, u64)>,
    end: u64,
    sequential: u64,
    depth: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Ahead {
    Next(usize),
    Stride(i64, usize),
}
impl Pattern {
    fn scan(&mut self, first: usize, last: usize, mode: Mode) -> usize {
        let capacity = match mode {
            Mode::Tap => 16,
            Mode::Scan => 8,
            Mode::Juice => 2,
            _ => 4,
        };
        let find = |gap| {
            self.streams
                .iter()
                .rposition(|(i, _)| first.checked_sub(*i) == Some(gap))
        };
        let found = find(1).or_else(|| {
            if matches!(mode, Mode::Tap | Mode::Juice) {
                None
            } else {
                find(2)
            }
        });
        let depth = if let Some((_, prior)) = found.and_then(|i| self.streams.remove(i)) {
            if mode == Mode::Juice {
                (prior * 2).clamp(1, 8)
            } else {
                (prior + 1).min(8)
            }
        } else if self.streams.iter().any(|(i, _)| *i == last) {
            return 0;
        } else {
            0
        };
        if self.streams.len() >= capacity {
            self.streams.pop_front();
        }
        self.streams.push_back((last, depth));
        depth
    }
    fn vote(&self) -> Option<i64> {
        if self.steps.len() < 3 {
            return None;
        }
        let (mut candidate, mut votes) = (0, 0);
        for &d in &self.steps {
            if votes == 0 {
                candidate = d
            }
            votes += if d == candidate { 1 } else { -1 };
        }
        (candidate != 0
            && self.steps.iter().filter(|&&d| d == candidate).count() * 2 > self.steps.len())
        .then_some(candidate)
    }
    pub fn observe(
        &mut self,
        mode: Mode,
        offset: u64,
        len: usize,
        first: usize,
        last: usize,
        useful: bool,
    ) -> Ahead {
        use Ahead::*;
        // Start with one neighbour for isolated reads. Grow on proven streams,
        // follow a stride when one emerges, and back off on unrelated jumps.
        if mode == Mode::Auto {
            return match self.observe(Mode::MultiStream, offset, len, first, last, useful) {
                Next(0) if self.steps.len() < 4 => Next(1),
                Next(n) => Next(n.min(6)),
                stride => stride,
            };
        }
        match mode {
            Mode::Demand => return Next(0),
            Mode::NextChunk => return Next(1),
            Mode::Scan | Mode::Tap | Mode::Juice => return Next(self.scan(first, last, mode)),
            _ => {}
        }
        let initial = self.prev.is_none();
        let contiguous = !initial && offset == self.end;
        self.sequential = if contiguous {
            self.sequential.saturating_add(len as u64)
        } else {
            len as u64
        };
        self.end = offset.saturating_add(len as u64);
        let adjacent = self
            .prev
            .is_some_and(|(i, _)| i.checked_add(1) == Some(first));
        let changed = self.prev.is_none_or(|(i, _)| i != first);
        if changed {
            if let Some((_, before)) = self.prev {
                if self.steps.len() == 9 {
                    self.steps.pop_front();
                }
                self.steps
                    .push_back((offset as i64).saturating_sub(before as i64));
            }
            self.prev = Some((last, offset));
        } else if first != last {
            self.prev = Some((last, offset))
        }
        if mode == Mode::Fixed {
            return Next(if adjacent || contiguous { 4 } else { 0 });
        }
        if mode == Mode::Leap {
            return self
                .vote()
                .filter(|_| changed)
                .map_or(Next(0), |d| Stride(d, 4));
        }
        if changed && !adjacent && !contiguous {
            self.depth = 1;
        }
        if useful {
            self.depth = (self.depth + 2).min(10)
        }
        let mut depth = if adjacent || contiguous && self.sequential >= 524288 {
            self.depth.max(1)
        } else {
            0
        };
        if mode == Mode::MultiStream {
            depth = depth.max(self.scan(first, last, mode));
            if initial && offset == 0 {
                return Next(2);
            }
        }
        if depth == 0 && changed {
            let n = self.steps.len();
            if n >= 2 && self.steps[n - 1] != 0 && self.steps[n - 1] == self.steps[n - 2] {
                return Stride(self.steps[n - 1], 2);
            }
            if mode == Mode::MultiStream
                && let Some(step) = self.vote()
            {
                return Stride(step, 3);
            }
        }
        Next(depth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interleaving() {
        let mut p = Pattern::default();
        for first in [1, 101, 201, 301] {
            assert_eq!(p.scan(first, first, Mode::MultiStream), 0)
        }
        for first in [2, 102, 202, 302] {
            assert_eq!(p.scan(first, first, Mode::MultiStream), 1)
        }
        assert_eq!(p.scan(4, 4, Mode::MultiStream), 2);
        assert_eq!(p.scan(900, 900, Mode::MultiStream), 0);
        assert_eq!(p.scan(103, 103, Mode::MultiStream), 0);
    }
    #[test]
    fn noise() {
        let mut p = Pattern::default();
        for i in [10, 15, 20, 25, 800, 30, 35, 40] {
            p.observe(Mode::Leap, i as u64 * 1024, 23, i, i, false);
        }
        assert_eq!(p.vote(), Some(5120));
        p.steps = VecDeque::from([1, 1, -1, -1]);
        assert_eq!(p.vote(), None);
    }
}
#[cfg(test)]
mod bench;
