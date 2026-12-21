use crate::{
    predict::{Ahead, Mode, Pattern},
    steam::Depot,
};
use anyhow::{Context, Result, bail, ensure};
use futures::stream::{self, StreamExt};
use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Weak},
    time::Duration,
};
use steamwire::cdn::{ChunkData, FileData};
use tokio::sync::{OnceCell, Semaphore};
use zeroize::Zeroizing;

pub const MIB: usize = 1 << 20;
#[cfg(test)]
pub(crate) const LARGE_FILE: u64 = 64 * MIB as u64;
#[cfg(test)]
pub(crate) const LOW_PRIORITY_FILE: u64 = 128 * MIB as u64;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Priorities {
    pub high: usize,
    pub normal: usize,
}
impl Default for Priorities {
    fn default() -> Self {
        Self {
            high: 64,
            normal: 128,
        }
    }
}
impl Priorities {
    pub fn valid(self) -> bool {
        self.high > 0 && self.high < self.normal && self.normal <= u32::MAX as usize
    }
    fn high(self, size: u64) -> bool {
        size < (self.high * MIB) as u64
    }
    fn low(self, size: u64) -> bool {
        size > (self.normal * MIB) as u64
    }
}
pub(crate) const SMALL_FILE: u64 = 256 * 1024;

fn half_mib(total: u64) -> usize {
    (total / 2 / MIB as u64) as usize
}

pub fn ram_limit() -> usize {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    half_mib(sys.total_memory())
}

pub struct Asset {
    pub file: FileData,
    depot: Arc<Depot>,
    pattern: Mutex<Pattern>,
}
impl Asset {
    pub fn new(mut file: FileData, depot: Arc<Depot>) -> Result<Self> {
        file.chunks.sort_by_key(|c| c.offset);
        let mut next = 0u64;
        for c in &file.chunks {
            ensure!(
                c.offset == next
                    && c.chunk_id.len() == 20
                    && (1..=4 << 20).contains(&c.uncompressed_length)
                    && (1..=5 << 20).contains(&c.compressed_length),
                "Invalid manifest chunk"
            );
            next = next
                .checked_add(c.uncompressed_length as u64)
                .context("Chunk overflow")?;
        }
        ensure!(
            next == file.total_size && next <= i64::MAX as u64,
            "Incomplete manifest"
        );
        Ok(Self {
            file,
            depot,
            pattern: Mutex::default(),
        })
    }
    fn index(&self, offset: u64) -> usize {
        self.file
            .chunks
            .partition_point(|c| c.offset + u64::from(c.uncompressed_length) <= offset)
    }
}
type Slot = OnceCell<Result<Zeroizing<Vec<u8>>, String>>;
struct Entry {
    slot: Arc<Slot>,
    age: u64,
    epoch: u64,
    cost: usize,
    spec: bool,
    protected: bool,
    low_priority: bool,
    decoded: usize,
}
impl Entry {
    fn rank(&self) -> (bool, u64, bool, bool, u64) {
        (
            !self.spec,
            self.epoch,
            self.protected,
            !self.low_priority,
            self.age,
        )
    }
}
#[derive(Default)]
struct Cache {
    priorities: Priorities,
    ticks: u64,
    pressure_cap: Option<usize>,
    trim_target: Option<usize>,
    recovery: u8,
    pressure_samples: u8,
    items: HashMap<Vec<u8>, Entry>,
    // Predictions, low-priority archives, normal demand, protected small reads.
    // The global clock makes every key unique, including simultaneous reads.
    order: BTreeMap<(bool, u64, bool, bool, u64), [u8; 20]>,
    protected_bytes: usize,
    active: usize,
    bytes: usize,
    budget: usize,
    clock: u64,
    hits: u64,
    wire: u64,
    speculative: u64,
    useful: u64,
    ready: u64,
    misses: u64,
    errors: u64,
    network: u64,
    decode: u64,
    samples: u64,
}
impl Cache {
    // Each age group spans twelve memory samples (~12 seconds). Recent
    // chunks win across tiers. Within a group prefer small files, then LRU.
    fn trim_protection(&mut self) {
        while self.protected_bytes > self.budget / 2 {
            let Some((&first, _)) = self.order.range((true, 0, false, false, 0)..).next() else {
                break;
            };
            let Some((&rank, &id)) = self
                .order
                .range((true, first.1, true, false, 0)..)
                .find(|((_, _, protected, _, _), _)| *protected)
            else {
                break;
            };
            self.order.remove(&rank);
            let e = self.items.get_mut(id.as_slice()).unwrap();
            e.protected = false;
            self.protected_bytes -= e.decoded;
            self.order.insert(e.rank(), id);
        }
    }
    fn rebalance(&mut self, maximum: usize, total: usize, free: usize, overcommitted: bool) {
        const MIN: usize = 32 * MIB;
        let ceiling = maximum.min((total / 2).max(MIN));
        let reserve = (total / 8).clamp(512 * MIB, 4096 * MIB);
        let safe = (free.saturating_add(self.bytes).saturating_sub(reserve / 2) / 5 * 4)
            .clamp(MIN, ceiling);
        // Commit can exceed physical RAM while the working set fits easily.
        // Confirm low headroom for three samples unless a cut is urgent.
        let critical = free <= reserve / 4;
        let low = free < reserve / 2 || (overcommitted && free < reserve);
        self.pressure_samples = if critical {
            3
        } else if low {
            (self.pressure_samples + 1).min(3)
        } else {
            0
        };
        let pressure = self.pressure_samples == 3;
        if pressure {
            // Cut once per episode. If available memory stays critically
            // low, cut again every five samples instead of immediately refilling.
            if self.pressure_cap.is_none()
                || self.recovery == 0
                || (free < reserve / 2 && self.recovery <= 25)
            {
                let cap = if self.budget == 0 {
                    ceiling
                } else {
                    self.budget
                };
                self.pressure_cap = Some((cap / 2).max(MIN));
                self.trim_target = Some(self.bytes / 2);
                self.recovery = 30;
            } else if free < reserve / 2 {
                self.recovery -= 1;
            } else {
                self.recovery = 30;
            }
        } else if self.recovery > 0 {
            self.recovery -= 1;
        } else if let Some(cap) = self.pressure_cap {
            let next = cap + 256 * MIB;
            self.pressure_cap = (next < ceiling).then_some(next);
        }
        self.budget = safe.min(self.pressure_cap.unwrap_or(ceiling));
        self.ticks += 1;
        let target = self.trim_target.unwrap_or(self.budget).min(self.budget);
        if self.evict(self.budget - target) {
            self.trim_target = None;
        }
    }
    fn evict(&mut self, need: usize) -> bool {
        self.trim_protection();
        self.make_space(need, false)
    }
    fn make_space(&mut self, need: usize, spec: bool) -> bool {
        while self.bytes + need > self.budget {
            let victim = self
                .order
                .iter()
                .take_while(|((demand, _, _, _, _), _)| !spec || !*demand)
                .find(|(_, id)| Arc::strong_count(&self.items[id.as_slice()].slot) == 1)
                .map(|(&rank, &id)| (rank, id));
            let Some((rank, id)) = victim else {
                return false;
            };
            self.order.remove(&rank);
            if let Some(old) = self.items.remove(id.as_slice()) {
                if old.protected {
                    self.protected_bytes -= old.decoded;
                }
                self.bytes -= old.cost;
            }
        }
        true
    }
    fn warm_slot(&mut self, c: &ChunkData, size: u64) -> Option<Arc<Slot>> {
        let cost = c.uncompressed_length as usize + 2 * c.compressed_length as usize;
        if cost > self.budget.saturating_sub(self.bytes) {
            return None;
        }
        self.reserve(c, true, size)
    }
    fn reserve(&mut self, c: &ChunkData, spec: bool, size: u64) -> Option<Arc<Slot>> {
        let id: [u8; 20] = c.chunk_id.as_slice().try_into().ok()?;

        let low_priority = self.priorities.low(size);
        let protect = !spec && self.priorities.high(size);
        self.clock += 1;
        if let Some(entry) = self.items.get_mut(&c.chunk_id) {
            if spec {
                return None;
            }
            self.order.remove(&entry.rank());
            // A shared chunk keeps the highest demand priority it has earned.
            entry.low_priority &= low_priority;
            if protect && !entry.protected {
                self.protected_bytes += entry.decoded;
                entry.protected = true;
            }
            entry.age = self.clock;
            entry.epoch = self.ticks / 12;
            if entry.slot.get().is_some() {
                self.hits += 1;
                if entry.spec {
                    self.ready += 1;
                }
            }
            if entry.spec {
                entry.spec = false;
                self.useful += 1;
            }
            self.order.insert(entry.rank(), id);
            let slot = entry.slot.clone();
            self.trim_protection();
            return Some(slot);
        }
        let cost = c.uncompressed_length as usize + 2 * c.compressed_length as usize;
        if !self.make_space(cost, spec) {
            return None;
        }
        let decoded = c.uncompressed_length as usize;
        if protect {
            self.protected_bytes += decoded;
        }
        self.order.insert(
            (!spec, self.ticks / 12, protect, !low_priority, self.clock),
            id,
        );
        self.active += 1;
        let slot = Arc::new(Slot::new());
        self.items.insert(
            c.chunk_id.clone(),
            Entry {
                slot: slot.clone(),
                age: self.clock,
                epoch: self.ticks / 12,
                cost,
                spec,
                protected: protect,
                low_priority,
                decoded,
            },
        );
        self.bytes += cost;
        self.trim_protection();
        if spec {
            self.speculative += 1
        } else {
            self.misses += 1
        }
        Some(slot)
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub bytes: usize,
    pub limit: usize,
    pub pressure: bool,
    pub recovering: bool,
    pub wire: u64,
    pub hits: u64,
    pub misses: u64,
    pub ready: u64,
    pub used: u64,
    pub issued: u64,
    pub errors: u64,
    pub network: u64,
    pub decode: u64,
    pub active: usize,
}
// Acquire narrower limits first: a queued archive chunk never occupies a
// transfer slot while waiting for permission to compete with short reads.
// A large user transfer limit must not produce hundreds of speculative
// downloads and decodes ahead of the first synchronous game reads.
const MAX_SPECULATIVE: usize = 24;
struct Transfers {
    launch_width: usize,
    total: Arc<Semaphore>,
    shared: Arc<Semaphore>,
    archives: Arc<Semaphore>,
    background: Arc<Semaphore>,
}
type Permit = tokio::sync::OwnedSemaphorePermit;
impl Transfers {
    fn new(n: usize) -> Self {
        let shared = n.saturating_sub((n / 8).max(2)).max(1);
        let lanes = shared.saturating_sub((n / 8).max(2)).max(1);
        let background = lanes.min(MAX_SPECULATIVE);
        Self {
            // Reserve part of the background capacity for near-read prediction.
            launch_width: background.saturating_sub((background / 6).max(1)).max(1),
            total: Arc::new(Semaphore::new(n)),
            shared: Arc::new(Semaphore::new(shared)),
            archives: Arc::new(Semaphore::new(lanes)),
            background: Arc::new(Semaphore::new(background)),
        }
    }
    async fn demand(&self, size: u64) -> Result<(Option<(Permit, Permit)>, Permit)> {
        let bulk = if size > SMALL_FILE {
            Some((
                self.archives.clone().acquire_owned().await?,
                self.shared.clone().acquire_owned().await?,
            ))
        } else {
            None
        };
        Ok((bulk, self.total.clone().acquire_owned().await?))
    }
    fn speculative(&self) -> Option<(Permit, Permit, Permit)> {
        let bg = self.background.clone().try_acquire_owned().ok()?;
        let shared = self.shared.clone().try_acquire_owned().ok()?;
        let mut slots = self.total.clone().try_acquire_many_owned(3).ok()?;
        Some((bg, shared, slots.split(1)?))
    }
}
pub struct Reader {
    cache: Mutex<Cache>,
    priorities: Priorities,
    transfers: Transfers,
    mode: Mode,
    maximum: usize,
    parallel: usize,
}
impl Reader {
    pub fn new(mode: Mode, cap: usize, parallel: usize) -> Arc<Self> {
        Self::configured(mode, cap, parallel, Priorities::default())
    }
    pub fn configured(
        mode: Mode,
        cap: usize,
        parallel: usize,
        priorities: Priorities,
    ) -> Arc<Self> {
        let reader = Arc::new(Self {
            priorities,
            cache: Mutex::new(Cache {
                priorities,
                ..Default::default()
            }),
            transfers: Transfers::new(parallel),
            mode,
            maximum: cap * MIB,
            parallel,
        });
        let mut sys = sysinfo::System::new();
        reader.adjust(&mut sys);
        let weak: Weak<Self> = Arc::downgrade(&reader);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(r) = weak.upgrade() else { break };
                r.adjust(&mut sys);
            }
        });
        reader
    }
    fn adjust(&self, sys: &mut sysinfo::System) {
        sys.refresh_memory();
        // On Windows sysinfo reports commit above physical memory as
        // used_swap. It is an early pressure signal, not per-process paging.
        self.cache.lock().rebalance(
            self.maximum,
            sys.total_memory() as usize,
            sys.available_memory() as usize,
            sys.used_swap() != 0,
        );
    }
    pub fn release_idle(&self) -> bool {
        let mut c = self.cache.lock();
        if c.items.values().any(|e| Arc::strong_count(&e.slot) > 1) {
            return false;
        }
        let old = std::mem::take(&mut c.items);
        c.order.clear();
        c.bytes = 0;
        c.trim_target = None;
        c.active = 0;
        c.protected_bytes = 0;
        drop(c);
        drop(old);
        true
    }
    pub fn snapshot(&self) -> Stats {
        let c = self.cache.lock();
        Stats {
            bytes: c.bytes,
            limit: c.budget,
            pressure: c.pressure_samples == 3,
            recovering: c.pressure_cap.is_some() && c.pressure_samples < 3,
            wire: c.wire,
            hits: c.hits,
            misses: c.misses,
            ready: c.ready,
            used: c.useful,
            issued: c.speculative,
            errors: c.errors,
            network: c.network / c.samples.max(1),
            decode: c.decode / c.samples.max(1),
            active: c.active,
        }
    }
    pub fn stats(&self) -> String {
        let c = self.cache.lock();
        format!(
            "RAM {}/{} MiB, CDN {} MiB, {} hits, {} misses, prefetch ready/used/issued {}/{}/{}, errors {}, avg network/decode {}/{} ms",
            c.bytes / MIB,
            c.budget / MIB,
            c.wire / MIB as u64,
            c.hits,
            c.misses,
            c.ready,
            c.useful,
            c.speculative,
            c.errors,
            c.network / c.samples.max(1),
            c.decode / c.samples.max(1)
        )
    }

    async fn fill(&self, file: &Asset, c: &ChunkData, slot: &Slot) -> Result<(), String> {
        let result = slot
            .get_or_init(|| async {
                let data = file.depot.fetch(c).await;
                let mut cache = self.cache.lock();

                cache.active -= 1;
                if let Some(e) = cache.items.get_mut(&c.chunk_id) {
                    let scratch = e.cost - c.uncompressed_length as usize;
                    e.cost -= scratch;
                    cache.bytes -= scratch;
                }
                match data {
                    Ok((bytes, network, decode)) => {
                        cache.samples += 1;
                        cache.network += network.as_millis() as u64;
                        cache.decode += decode.as_millis() as u64;
                        cache.wire += u64::from(c.compressed_length);
                        Ok(Zeroizing::new(bytes))
                    }
                    Err(e) => {
                        cache.errors += 1;
                        if let Some(entry) = cache.items.remove(&c.chunk_id) {
                            cache.order.remove(&entry.rank());
                            if entry.protected {
                                cache.protected_bytes -= entry.decoded;
                            }
                            cache.bytes -= entry.cost
                        }
                        Err(e.to_string())
                    }
                }
            })
            .await;
        result.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    async fn part(&self, file: &Asset, c: &ChunkData, start: usize, out: &mut [u8]) -> Result<()> {
        // A hit or an already admitted transfer never waits behind new work.
        let existing = {
            let mut cache = self.cache.lock();
            if cache.items.contains_key(&c.chunk_id) {
                cache.reserve(c, false, file.file.total_size)
            } else {
                None
            }
        };
        let mut permit = None;
        let slot = if let Some(s) = existing {
            s
        } else {
            permit = Some(self.transfers.demand(file.file.total_size).await?);
            loop {
                if let Some(s) = self.cache.lock().reserve(c, false, file.file.total_size) {
                    break s;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        self.fill(file, c, &slot)
            .await
            .map_err(anyhow::Error::msg)?;
        drop(permit);
        let bytes = slot
            .get()
            .and_then(|v| v.as_ref().ok())
            .context("Missing verified chunk")?;
        out.copy_from_slice(
            bytes
                .get(start..start + out.len())
                .context("Chunk outside manifest")?,
        );
        Ok(())
    }

    // Never queue a speculative waiter ahead of the game. Keep two transfer
    // permits available and do not evict prior work to warm another chunk.
    pub async fn warm(
        &self,
        files: Vec<Arc<Asset>>,
        history: &[[u8; 20]],
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) {
        if self.parallel <= 2 || self.mode == Mode::Demand || *stop.borrow() {
            return;
        }
        let started = std::time::Instant::now();
        let mut positions = HashMap::new();
        let wanted: std::collections::HashSet<_> = history.iter().copied().collect();
        let mut queue = Vec::new();
        for (f, file) in files.iter().enumerate() {
            let high = self.priorities.high(file.file.total_size);
            if high || !wanted.is_empty() {
                for (i, c) in file.file.chunks.iter().enumerate() {
                    if wanted.contains(c.chunk_id.as_slice()) {
                        positions.insert(c.chunk_id.as_slice(), (f, i));
                    } else if high {
                        queue.push((f, i));
                    }
                }
            }
        }
        let mut jobs: Vec<_> = history
            .iter()
            .filter_map(|id| positions.remove(id.as_slice()))
            .collect();
        jobs.extend(queue);
        let count = jobs.len();
        let completed = std::sync::atomic::AtomicUsize::new(0);
        let work = stream::iter(jobs).for_each_concurrent(self.transfers.launch_width, |(f, i)| {
            let completed = &completed;
            let file = &files[f];
            async move {
                let chunk = &file.file.chunks[i];
                if self.cache.lock().items.contains_key(&chunk.chunk_id) {
                    return;
                }
                let _permit = loop {
                    if let Some(permit) = self.transfers.speculative() {
                        break permit;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                };
                let slot = self.cache.lock().warm_slot(chunk, file.file.total_size);
                if let Some(slot) = slot
                    && self.fill(file, chunk, &slot).await.is_ok()
                {
                    completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });
        tokio::select! {
            _=stop.changed()=>{},
            _=work=>println!("Launch preload: {count} candidate chunks, {} new chunks in {:?}. {}",completed.load(std::sync::atomic::Ordering::Relaxed),started.elapsed(),self.stats())
        }
    }

    fn prefetch(self: &Arc<Self>, file: &Arc<Asset>, i: usize) {
        // Claim and release the two demand slots atomically with admission.
        let Some(permit) = self.transfers.speculative() else {
            return;
        };
        let Some(c) = file.file.chunks.get(i) else {
            return;
        };
        let Some(slot) = self.cache.lock().reserve(c, true, file.file.total_size) else {
            return;
        };
        let file = file.clone();
        let reader = self.clone();
        tokio::spawn(async move {
            let _guard = permit;
            let _ = reader.fill(&file, &file.file.chunks[i], &slot).await;
        });
    }

    // WinFsp can flush unmodified pages on truncate. Never fetch data just
    // to decide whether to skip a writeback.
    pub fn matches(&self, file: &Asset, mut offset: u64, mut bytes: &[u8]) -> bool {
        let cache = self.cache.lock();
        while !bytes.is_empty() {
            let Some(c) = file.file.chunks.get(file.index(offset)) else {
                return false;
            };
            let Some(decoded) = cache
                .items
                .get(&c.chunk_id)
                .and_then(|e| e.slot.get())
                .and_then(|v| v.as_ref().ok())
            else {
                return false;
            };
            let start = (offset - c.offset) as usize;
            let n = bytes.len().min(decoded.len().saturating_sub(start));
            if n == 0 || decoded[start..start + n] != bytes[..n] {
                return false;
            }
            bytes = &bytes[n..];
            offset += n as u64;
        }
        true
    }

    pub async fn read(
        self: &Arc<Self>,
        file: &Arc<Asset>,
        offset: u64,
        mut out: &mut [u8],
    ) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        let end = offset.checked_add(out.len() as u64).context("Overflow")?;
        ensure!(end <= file.file.total_size, "Read past EOF");
        let first = file.index(offset);
        let last = file.index(end - 1);
        let chunks = &file.file.chunks;
        let useful = self
            .cache
            .lock()
            .items
            .get(&chunks[first].chunk_id)
            .is_some_and(|e| e.spec);
        let prediction =
            file.pattern
                .lock()
                .observe(self.mode, offset, out.len(), first, last, useful);
        let mut parts = Vec::new();
        for c in &chunks[first..=last] {
            let start = offset.saturating_sub(c.offset) as usize;
            let n = (c.uncompressed_length as usize - start).min(out.len());
            let (dst, tail) = out.split_at_mut(n);
            out = tail;
            parts.push(self.part(file, c, start, dst));
        }
        if !out.is_empty() {
            bail!("Incomplete request")
        }
        let fetch = stream::iter(parts)
            .buffer_unordered(self.parallel)
            .collect::<Vec<_>>();
        let predict = async {
            if !self.priorities.high(file.file.total_size) {
                return;
            }
            match prediction {
                Ahead::Next(count) => {
                    for i in 1..=count {
                        self.prefetch(file, last + i)
                    }
                }
                Ahead::Stride(step, count) => {
                    for i in 1..=count {
                        let Some(pos) = step
                            .checked_mul(i as i64)
                            .and_then(|v| offset.checked_add_signed(v))
                        else {
                            break;
                        };
                        if pos >= file.file.total_size {
                            break;
                        }
                        let idx = file.index(pos);
                        if idx < first || idx > last {
                            self.prefetch(file, idx)
                        }
                    }
                }
            }
        };
        let (results, ()) = tokio::join!(biased;fetch,predict);
        for result in results {
            result?
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    const BIG: u64 = LARGE_FILE;
    fn chunk(i: u32) -> ChunkData {
        let mut chunk_id = vec![0; 20];
        chunk_id[..4].copy_from_slice(&i.to_le_bytes());
        ChunkData {
            chunk_id,
            uncompressed_length: 1,
            ..Default::default()
        }
    }
    #[tokio::test]
    async fn launch_and_demand_run_concurrently_at_every_setting() {
        use futures::FutureExt;
        for n in 16..=512 {
            tokio::task::yield_now().await; // Reset the cooperative task budget between cases.
            let t = Transfers::new(n);
            let preload: Vec<_> = (0..t.launch_width)
                .map(|_| t.speculative().unwrap())
                .collect();
            let prediction = t.speculative().unwrap();
            let archive = t.demand(LARGE_FILE).now_or_never().unwrap().unwrap();
            let small = t.demand(100_000).now_or_never().unwrap().unwrap();
            assert!(preload.len() <= 20);
            drop((archive, small, prediction, preload));
            assert_eq!(t.total.available_permits(), n);
        }
    }
    #[tokio::test]
    async fn small_demand_skips_saturated_archive_queue() -> Result<()> {
        use futures::FutureExt;
        let t = Transfers::new(16);
        let mut archive = Vec::new();
        for _ in 0..12 {
            archive.push(t.demand(LARGE_FILE).await?);
        }
        let waiting = t.demand(LARGE_FILE);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        let a = t.speculative().unwrap();
        let b = t.speculative().unwrap();
        assert!(t.speculative().is_none());
        let small = t.demand(100_000).now_or_never().unwrap()?;
        let other = t.demand(SMALL_FILE).now_or_never().unwrap()?;
        assert_eq!(t.total.available_permits(), 0);
        drop((a, b, small, other, archive));
        drop(waiting.await?);
        assert_eq!(t.total.available_permits(), 16);
        Ok(())
    }
    #[test]
    fn warm_is_bounded_shared_and_promoted_on_read() {
        let mut c = Cache {
            budget: 2,
            ..Default::default()
        };
        let slot = c.warm_slot(&chunk(1), LARGE_FILE - 1).unwrap();
        assert!(c.warm_slot(&chunk(1), 10).is_none());
        assert!(Arc::ptr_eq(
            &slot,
            &c.reserve(&chunk(1), false, 10).unwrap()
        ));
        assert_eq!((c.useful, c.protected_bytes), (1, 1));
        drop(c.warm_slot(&chunk(2), 10).unwrap());
        assert!(c.warm_slot(&chunk(3), 10).is_none());
        assert_eq!(c.items.len(), 2);
    }
    #[test]
    fn archive_chunks_share_slots_and_evict_in_priority_order() {
        let mut c = Cache {
            budget: 3,
            ..Default::default()
        };
        c.reserve(&chunk(1), false, LOW_PRIORITY_FILE - 1).unwrap();
        let a = c.reserve(&chunk(2), false, LOW_PRIORITY_FILE + 1).unwrap();
        let b = c.reserve(&chunk(2), false, LOW_PRIORITY_FILE + 1).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(c.misses, 2);
        drop((a, b));
        c.reserve(&chunk(3), false, LOW_PRIORITY_FILE + 1).unwrap();
        c.reserve(&chunk(4), false, LARGE_FILE).unwrap();
        assert!(!c.items.contains_key(&chunk(2).chunk_id));
        // A smaller file sharing chunk 3 promotes it permanently to normal priority.
        c.reserve(&chunk(3), false, LARGE_FILE).unwrap();
        c.reserve(&chunk(3), false, LOW_PRIORITY_FILE + 1).unwrap();
        c.reserve(&chunk(5), false, LOW_PRIORITY_FILE + 1).unwrap();
        assert!(!c.items.contains_key(&chunk(1).chunk_id));
        c.budget = 2;
        assert!(c.evict(0));
        assert!(c.items.contains_key(&chunk(3).chunk_id));
        assert!(c.items.contains_key(&chunk(4).chunk_id));
        assert_eq!(c.order.len(), 2);
    }
    #[test]
    fn stale_chunks_yield_to_current_map() {
        let mut c = Cache {
            budget: 2,
            ..Default::default()
        };
        c.reserve(&chunk(1), false, 1).unwrap();
        c.ticks += 12;
        c.reserve(&chunk(2), false, LOW_PRIORITY_FILE + 1).unwrap();
        c.reserve(&chunk(3), false, LOW_PRIORITY_FILE + 1).unwrap();
        assert!(!c.items.contains_key(&chunk(1).chunk_id));
        let p = Priorities { high: 4, normal: 9 };
        assert!(p.high(4 * MIB as u64 - 1) && !p.high(4 * MIB as u64));
        assert!(p.low(9 * MIB as u64 + 1) && !p.low(9 * MIB as u64));
    }
    #[test]
    fn pressure_halves_limit_and_contents_then_waits_to_recover() {
        let mut c = Cache {
            budget: 128 * MIB,
            ..Default::default()
        };
        for i in 0..8 {
            let mut ch = chunk(i);
            ch.uncompressed_length = 8 * MIB as u32;
            c.reserve(&ch, false, LARGE_FILE).unwrap();
        }
        let sample =
            |c: &mut Cache, pressure| c.rebalance(128 * MIB, 8192 * MIB, 4096 * MIB, pressure);
        for _ in 0..5 {
            sample(&mut c, true);
        }
        assert!(c.pressure_cap.is_none());
        c.rebalance(128 * MIB, 8192 * MIB, 900 * MIB, true);
        sample(&mut c, false);
        assert!(c.pressure_cap.is_none());
        for _ in 0..3 {
            c.rebalance(128 * MIB, 8192 * MIB, 1023 * MIB, true);
        }
        assert_eq!((c.budget, c.bytes), (64 * MIB, 32 * MIB));
        sample(&mut c, true);
        sample(&mut c, false);
        assert_eq!(c.budget, 64 * MIB);
        for _ in 0..31 {
            sample(&mut c, false);
        }
        assert_eq!(c.budget, 128 * MIB);
        c.rebalance(128 * MIB, 8192 * MIB, 256 * MIB, false);
        assert_eq!(c.budget, 32 * MIB);
        assert!(c.bytes <= 16 * MIB);
    }
    #[test]
    fn clearing_waits_for_inflight_read_and_preserves_counters() {
        let mut cache = Cache {
            budget: 8,
            ..Default::default()
        };
        let live = cache.reserve(&chunk(1), false, LARGE_FILE).unwrap();
        let r = Reader {
            cache: Mutex::new(cache),
            priorities: Default::default(),
            transfers: Transfers::new(16),
            mode: Mode::Auto,
            maximum: 32 * MIB,
            parallel: 16,
        };
        assert!(!r.release_idle());
        assert_eq!(r.snapshot().bytes, 1);
        drop(live);
        assert!(r.release_idle());
        assert_eq!(
            (r.snapshot().bytes, r.snapshot().active, r.snapshot().misses),
            (0, 0, 1)
        );
    }
    #[test]
    fn ram_ceiling_rounds_down() {
        assert_eq!(half_mib(0), 0);
        assert_eq!(half_mib(8191 * MIB as u64), 4095);
        assert_eq!(half_mib(32768 * MIB as u64), 16384);
    }
    #[test]
    fn small_files_survive_a_map_scan() {
        let mut c = Cache {
            budget: 8,
            ..Default::default()
        };
        for i in 0..4 {
            c.reserve(&chunk(i), false, SMALL_FILE).unwrap();
        }
        for i in 4..100 {
            c.reserve(&chunk(i), false, BIG).unwrap();
        }
        for i in 0..4 {
            assert!(c.items.contains_key(&chunk(i).chunk_id));
        }
        assert_eq!(c.protected_bytes, 4);
        assert_eq!(c.bytes, 8);
        assert_eq!(c.order.len(), 8);
        assert!(!c.items.contains_key(&chunk(95).chunk_id));
        assert!(c.reserve(&chunk(101), true, 1).is_none());
        c.budget = 2;
        assert!(c.evict(0));
        assert_eq!(c.protected_bytes, 1);
        assert!(c.items.contains_key(&chunk(3).chunk_id));
    }
    #[test]
    fn shared_chunk_promotes_only_on_small_file_demand() {
        let mut c = Cache {
            budget: 4,
            ..Default::default()
        };
        c.reserve(&chunk(0), true, 1).unwrap();
        assert_eq!(c.protected_bytes, 0);
        c.reserve(&chunk(0), false, LARGE_FILE).unwrap();
        assert_eq!(c.protected_bytes, 0);
        c.reserve(&chunk(0), false, 1).unwrap();
        c.reserve(&chunk(0), false, BIG).unwrap();
        assert_eq!(c.protected_bytes, 1);
        assert_eq!(c.order.len(), 1);
        for i in 1..5 {
            c.reserve(&chunk(i), false, 1).unwrap();
        }
        assert_eq!(c.protected_bytes, 2);
        assert!(!c.items.contains_key(&chunk(0).chunk_id));
    }
    #[test]
    fn protected_reads_and_promotion() {
        let mut c = Cache {
            budget: 3,
            ..Default::default()
        };
        let pinned = c.reserve(&chunk(0), false, BIG).unwrap();
        c.reserve(&chunk(1), true, BIG).unwrap();
        c.reserve(&chunk(2), true, BIG).unwrap();
        c.reserve(&chunk(1), false, BIG).unwrap();
        c.reserve(&chunk(3), false, BIG).unwrap();
        assert_eq!(c.useful, 1);
        assert!(c.items.contains_key(&chunk(1).chunk_id));
        assert!(!c.items.contains_key(&chunk(2).chunk_id));
        c.budget = 0;
        assert!(!c.evict(0));
        assert_eq!(c.bytes, 1);
        drop(pinned);
        assert!(c.evict(0));
        assert!(c.items.is_empty());
        assert!(c.order.is_empty());
    }
    #[test]
    fn prediction_never_displaces_demand() {
        let mut c = Cache {
            budget: 1,
            ..Default::default()
        };
        c.reserve(&chunk(1), false, BIG).unwrap();
        assert!(c.reserve(&chunk(2), true, BIG).is_none());
        assert_eq!(c.order.len(), 1);
        assert!(c.items.contains_key(&chunk(1).chunk_id));
    }
    #[test]
    #[ignore = "local metadata-only eviction microbenchmark"]
    fn eviction_cost() {
        let mut results = vec![];
        for _ in 0..5 {
            let mut c = Cache {
                budget: 8192,
                ..Default::default()
            };
            for i in 0..8192 {
                c.reserve(&chunk(i), false, BIG).unwrap();
            }
            let start = std::time::Instant::now();
            for i in 8192..10240 {
                c.reserve(&chunk(i), false, BIG).unwrap();
            }
            results.push(start.elapsed());
            assert_eq!(c.items.len(), 8192);
            assert!(!c.items.contains_key(&chunk(2047).chunk_id));
        }
        results.sort();
        println!(
            "2,048 replacements at 8,192 entries, median {:?}",
            results[2]
        );
    }
}
