use crate::{
    predict::{Ahead, Mode, Pattern},
    steam::Depot,
};
use anyhow::{Context, Result, bail, ensure};
use futures::stream::{self, StreamExt};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
    time::Duration,
};
use steamwire::cdn::{ChunkData, FileData};
use tokio::sync::{OnceCell, Semaphore};
use zeroize::Zeroizing;

pub const MIB: usize = 1 << 20;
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
}
#[derive(Default)]
struct Cache {
    items: HashMap<Vec<u8>, Entry>,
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
    fn evict(&mut self, need: usize) -> bool {
        while self.bytes + need > self.budget {
            let Some(id) = self
                .items
                .iter()
                .filter(|(_, e)| Arc::strong_count(&e.slot) == 1)
                .min_by_key(|(_, e)| (!e.spec, e.age))
                .map(|(id, _)| id.clone())
            else {
                return false;
            };
            if let Some(old) = self.items.remove(&id) {
                self.bytes -= old.cost;
            }
        }
        true
    }
    fn reserve(&mut self, c: &ChunkData, spec: bool) -> Option<Arc<Slot>> {
        self.clock += 1;
        if let Some(entry) = self.items.get_mut(&c.chunk_id) {
            if spec {
                return None;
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
            return Some(entry.slot.clone());
        }
        let cost = c.uncompressed_length as usize + 2 * c.compressed_length as usize;
        if !self.evict(cost) {
            return None;
        }
        let slot = Arc::new(Slot::new());
        self.items.insert(
            c.chunk_id.clone(),
            Entry {
                slot: slot.clone(),
                age: self.clock,
                cost,
                spec,
            },
        );
        self.bytes += cost;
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
pub struct Reader {
    cache: Mutex<Cache>,
    limit: Arc<Semaphore>,
    mode: Mode,
    maximum: usize,
}
impl Reader {
    pub fn new(mode: Mode, cap: usize, parallel: usize) -> Arc<Self> {
        let reader = Arc::new(Self {
            cache: Mutex::default(),
            limit: Arc::new(Semaphore::new(parallel)),
            mode,
            maximum: cap * MIB,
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
            active: c.items.values().filter(|e| e.slot.get().is_none()).count(),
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
                cache.reserve(c, false)
            } else {
                None
            }
        };
        let mut permit = None;
        let slot = if let Some(s) = existing {
            s
        } else {
            permit = Some(self.limit.acquire().await?);
            loop {
                if let Some(s) = self.cache.lock().reserve(c, false) {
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

    fn prefetch(self: &Arc<Self>, file: &Arc<Asset>, i: usize) {
        if self.limit.available_permits() <= 2 {
            return;
        }
        let Ok(permit) = self.limit.clone().try_acquire_owned() else {
            return;
        };
        let Some(c) = file.file.chunks.get(i) else {
            return;
        };
        let Some(slot) = self.cache.lock().reserve(c, true) else {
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
        let fetch = stream::iter(parts).buffer_unordered(16).collect::<Vec<_>>();
        let predict = async {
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
