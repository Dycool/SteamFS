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
pub(crate) const LARGE_FILE: u64 = 64 * MIB as u64;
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
    cost: usize,
    spec: bool,
    protected: bool,
    decoded: usize,
}
impl Entry {
    fn rank(&self) -> (bool, bool, u64) {
        (!self.spec, self.protected, self.age)
    }
}
#[derive(Default)]
struct Cache {
    items: HashMap<Vec<u8>, Entry>,
    flights: HashMap<[u8; 20], (Arc<Slot>, usize)>,
    // Untouched predictions, ordinary demand, then recent small-file demand.
    // The global clock makes every key unique, including simultaneous reads.
    order: BTreeMap<(bool, bool, u64), [u8; 20]>,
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
// Only concurrent callers share these slots. No completed entry enters the LRU.
struct Flight<'a> {
    cache: &'a Mutex<Cache>,
    id: [u8; 20],
    slot: Option<Arc<Slot>>,
}
impl<'a> Flight<'a> {
    fn join(cache: &'a Mutex<Cache>, chunk: &ChunkData, admit: bool) -> Option<Self> {
        let id: [u8; 20] = chunk.chunk_id.as_slice().try_into().ok()?;
        let cost = chunk.uncompressed_length as usize + 2 * chunk.compressed_length as usize;
        let mut c = cache.lock();
        let slot = if let Some(existing) = c.flights.get(&id) {
            existing.0.clone()
        } else {
            if !admit || !c.make_space(cost, false) {
                return None;
            }
            c.bytes += cost;
            c.active += 1;
            c.misses += 1;
            let slot = Arc::new(Slot::new());
            c.flights.insert(id, (slot.clone(), cost));
            slot
        };
        Some(Self {
            cache,
            id,
            slot: Some(slot),
        })
    }
}
impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut cache = self.cache.lock();
        // Release under the same lock as join, even on cancellation or error.
        drop(self.slot.take());
        if Arc::strong_count(&cache.flights[&self.id].0) == 1 {
            let (_, cost) = cache.flights.remove(&self.id).unwrap();
            cache.bytes -= cost;
            cache.active -= 1;
        }
    }
}
impl Cache {
    // Demotion preserves the original access age. Protection never pins data.
    fn trim_protection(&mut self) {
        while self.protected_bytes > self.budget / 2 {
            let mut recent = self.order.range((true, true, 0)..);
            let Some((&rank, &id)) = recent.next() else {
                break;
            };
            self.order.remove(&rank);
            let entry = self.items.get_mut(id.as_slice()).unwrap();
            entry.protected = false;
            self.protected_bytes -= entry.decoded;
            self.order.insert(entry.rank(), id);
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
                .take_while(|((demand, _, _), _)| !spec || !*demand)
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
        if size >= LARGE_FILE || cost > self.budget.saturating_sub(self.bytes) {
            return None;
        }
        self.reserve(c, true, size)
    }
    fn reserve(&mut self, c: &ChunkData, spec: bool, size: u64) -> Option<Arc<Slot>> {
        let id: [u8; 20] = c.chunk_id.as_slice().try_into().ok()?;
        if size >= LARGE_FILE {
            return None;
        }
        let protect = !spec && size <= SMALL_FILE;
        self.clock += 1;
        if let Some(entry) = self.items.get_mut(&c.chunk_id) {
            if spec {
                return None;
            }
            self.order.remove(&entry.rank());
            if protect && !entry.protected {
                self.protected_bytes += entry.decoded;
                entry.protected = true;
            }
            entry.age = self.clock;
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
        self.order.insert((!spec, protect, self.clock), id);
        self.active += 1;
        let slot = Arc::new(Slot::new());
        self.items.insert(
            c.chunk_id.clone(),
            Entry {
                slot: slot.clone(),
                age: self.clock,
                cost,
                spec,
                protected: protect,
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
struct Transfers {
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
        Self {
            total: Arc::new(Semaphore::new(n)),
            shared: Arc::new(Semaphore::new(shared)),
            archives: Arc::new(Semaphore::new(lanes)),
            background: Arc::new(Semaphore::new(lanes)),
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
    fn speculative(&self, size: u64) -> Option<(Option<Permit>, Permit, Permit, Permit)> {
        let bulk = if size >= LARGE_FILE {
            Some(self.archives.clone().try_acquire_owned().ok()?)
        } else {
            None
        };
        let bg = self.background.clone().try_acquire_owned().ok()?;
        let shared = self.shared.clone().try_acquire_owned().ok()?;
        let mut slots = self.total.clone().try_acquire_many_owned(3).ok()?;
        Some((bulk, bg, shared, slots.split(1)?))
    }
}
pub struct Reader {
    cache: Mutex<Cache>,
    transfers: Transfers,
    mode: Mode,
    maximum: usize,
    parallel: usize,
}
impl Reader {
    pub fn new(mode: Mode, cap: usize, parallel: usize) -> Arc<Self> {
        let reader = Arc::new(Self {
            cache: Mutex::default(),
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
                tokio::time::sleep(Duration::from_secs(3)).await;
                let Some(r) = weak.upgrade() else { break };
                r.adjust(&mut sys);
            }
        });
        reader
    }
    fn adjust(&self, sys: &mut sysinfo::System) {
        sys.refresh_memory();
        let free = sys.available_memory() as usize;
        let mut c = self.cache.lock();
        c.budget =
            ((free + c.bytes).saturating_sub(4096 * MIB) * 4 / 5).clamp(32 * MIB, self.maximum);
        if free < 2048 * MIB {
            c.budget = c.budget.min((c.bytes / 2).max(32 * MIB));
        }
        let half = half_mib(sys.total_memory()) * MIB;
        if half >= 32 * MIB {
            c.budget = c.budget.min(half);
        }
        c.evict(0);
    }
    pub fn snapshot(&self) -> Stats {
        let c = self.cache.lock();
        Stats {
            bytes: c.bytes,
            limit: c.budget,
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
                let stream = file.file.total_size >= LARGE_FILE;
                if !stream {
                    cache.active -= 1;
                    if let Some(e) = cache.items.get_mut(&c.chunk_id) {
                        let scratch = e.cost - c.uncompressed_length as usize;
                        e.cost -= scratch;
                        cache.bytes -= scratch;
                    }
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
                        if !stream && let Some(entry) = cache.items.remove(&c.chunk_id) {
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

    async fn stream_part(
        &self,
        file: &Asset,
        c: &ChunkData,
        start: usize,
        out: &mut [u8],
    ) -> Result<()> {
        let _permit;
        let flight = if let Some(f) = Flight::join(&self.cache, c, false) {
            f
        } else {
            _permit = self.transfers.demand(file.file.total_size).await?;
            loop {
                if let Some(f) = Flight::join(&self.cache, c, true) {
                    break f;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let slot = flight.slot.as_ref().unwrap();
        self.fill(file, c, slot).await.map_err(anyhow::Error::msg)?;
        let bytes = slot
            .get()
            .and_then(|v| v.as_ref().ok())
            .context("Missing streamed chunk")?;
        let data = bytes.get(start..start + out.len()).context("Short chunk")?;
        out.copy_from_slice(data);
        Ok(())
    }

    async fn part(&self, file: &Asset, c: &ChunkData, start: usize, out: &mut [u8]) -> Result<()> {
        if file.file.total_size >= LARGE_FILE {
            return self.stream_part(file, c, start, out).await;
        }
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
    pub async fn warm(&self, files: Vec<Arc<Asset>>, mut stop: tokio::sync::watch::Receiver<bool>) {
        if self.parallel <= 2 || self.mode == Mode::Demand || *stop.borrow() {
            return;
        }
        let started = std::time::Instant::now();
        let count = files.len();
        let completed = std::sync::atomic::AtomicUsize::new(0);
        let work = stream::iter(files).for_each_concurrent(self.parallel - 2, |file| {
            let completed = &completed;
            async move {
                if file.file.total_size >= LARGE_FILE {
                    return;
                }
                for chunk in &file.file.chunks {
                    let _permit = loop {
                        if let Some(permit) = self.transfers.speculative(file.file.total_size) {
                            break permit;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    };
                    let slot = self.cache.lock().warm_slot(chunk, file.file.total_size);
                    if let Some(slot) = slot
                        && self.fill(&file, chunk, &slot).await.is_ok()
                    {
                        completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
        });
        tokio::select! {
            _=stop.changed()=>{},
            _=work=>println!("Launch preload: {count} small files considered, {} new chunks in {:?}. {}",completed.load(std::sync::atomic::Ordering::Relaxed),started.elapsed(),self.stats())
        }
    }

    fn prefetch(self: &Arc<Self>, file: &Arc<Asset>, i: usize) {
        // Claim and release the two demand slots atomically with admission.
        let Some(permit) = self.transfers.speculative(file.file.total_size) else {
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
        if file.file.total_size >= LARGE_FILE {
            return false;
        }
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
            if file.file.total_size >= LARGE_FILE {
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
    const BIG: u64 = LARGE_FILE - 1;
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
        let a = t.speculative(100_000).unwrap();
        let b = t.speculative(100_000).unwrap();
        assert!(t.speculative(100_000).is_none());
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
        assert!(c.warm_slot(&chunk(1), LARGE_FILE).is_none());
        assert!(c.reserve(&chunk(1), false, LARGE_FILE).is_none());
        assert!(c.reserve(&chunk(1), true, LARGE_FILE + 1).is_none());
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
    fn bypass_releases_on_last_reader() {
        let cache = Mutex::new(Cache {
            budget: 1,
            ..Default::default()
        });
        let a = Flight::join(&cache, &chunk(1), true).unwrap();
        let b = Flight::join(&cache, &chunk(1), false).unwrap();
        assert_eq!(cache.lock().misses, 1);
        assert!(Flight::join(&cache, &chunk(2), true).is_none());
        drop(a);
        assert_eq!(cache.lock().bytes, 1);
        drop(b);
        assert!(Flight::join(&cache, &chunk(1), false).is_none());
        let c = cache.lock();
        assert_eq!((c.bytes, c.active), (0, 0));
        assert!(c.items.is_empty() && c.order.is_empty() && c.flights.is_empty());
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
        c.reserve(&chunk(0), false, SMALL_FILE + 1).unwrap();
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
